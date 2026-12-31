use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use tools::{AgentPath, AgentStatus, ForkTurns, SubagentError};

use super::config::{ChildConfigResolver, ChildSessionConfig, ReloadConfigError};
use super::store::{valid_session_id, AgentRecord, SubagentStore, AGENT_RECORD_VERSION};

pub struct SubagentBoot {
    pub store: SubagentStore,
    pub records: Vec<AgentRecord>,
    pub(super) pending_mail: Vec<super::store::PendingResultMail>,
    pub(super) high_water: HashMap<String, u64>,
}

impl SubagentBoot {
    pub fn empty(store: SubagentStore) -> Self {
        Self {
            store,
            records: Vec::new(),
            pending_mail: Vec::new(),
            high_water: HashMap::new(),
        }
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.store.directory().to_path_buf()
    }

    pub async fn load(
        root_path: PathBuf,
        resolver: &dyn ChildConfigResolver,
    ) -> Result<Self, SubagentError> {
        let res = Self::load_inner(&root_path, resolver).await;
        if let Err(SubagentError::Persistence(ref detail)) = res {
            let sanitized = tools::redact_sensitive_text(detail.trim());
            tracing::warn!(
                root_path = %root_path.display(),
                category = "persistence",
                reason = sanitized.as_str(),
                "subagent boot persistence failed: {sanitized}"
            );
        }
        res
    }

    async fn load_inner(
        root_path: &Path,
        resolver: &dyn ChildConfigResolver,
    ) -> Result<Self, SubagentError> {
        let root_session_id = root_path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .ok_or_else(|| {
                SubagentError::Persistence(format!(
                    "root session path has no file stem: {}",
                    root_path.display()
                ))
            })?
            .to_string();

        let store = SubagentStore::open(root_path)?;
        validate_store_directory(store.directory())?;

        let mut records = Vec::new();
        for path in store.list_meta_paths()? {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| {
                    SubagentError::Persistence(format!(
                        "metadata filename is not valid UTF-8: {}",
                        path.display()
                    ))
                })?;

            // Exact chat usage sidecar `<valid session ID>.jsonl.meta.json` MUST be skipped.
            if let Some(sidecar_sid) = name.strip_suffix(".jsonl.meta.json") {
                if valid_session_id(sidecar_sid) {
                    continue;
                }
                return Err(SubagentError::Persistence(format!(
                    "malformed subagent metadata filename: {}",
                    path.display()
                )));
            }

            let Some(session_id) = name.strip_suffix(".meta.json") else {
                continue;
            };
            if !valid_session_id(session_id) {
                return Err(SubagentError::Persistence(format!(
                    "malformed subagent session id in metadata filename: {}",
                    path.display()
                )));
            }

            let record = store.read_record(session_id)?;
            validate_loaded_record(&store, &path, &root_session_id, session_id, &record)?;
            records.push(record);
        }

        validate_tree_graph(store.directory(), &root_session_id, &records)?;

        records.sort_by(|left, right| {
            let left_depth = AgentPath::parse_absolute(&left.canonical_path)
                .map(|p| p.depth())
                .unwrap_or(0);
            let right_depth = AgentPath::parse_absolute(&right.canonical_path)
                .map(|p| p.depth())
                .unwrap_or(0);
            left_depth
                .cmp(&right_depth)
                .then_with(|| left.canonical_path.cmp(&right.canonical_path))
        });

        for record in &mut records {
            normalize_recovered(&store, record, resolver).await;
            if !record.history_only {
                store.write_record(record)?;
            }
        }

        let pending_mail = store.pending_mail()?;
        let mut high_water = store.mail_high_water()?;
        for mail in &pending_mail {
            let entry = high_water
                .entry(mail.identity.recipient_session_id.clone())
                .or_default();
            *entry = (*entry).max(mail.identity.inbox_seq);
        }
        Ok(Self {
            store,
            records,
            pending_mail,
            high_water,
        })
    }
}

fn validate_store_directory(directory: &Path) -> Result<(), SubagentError> {
    let subagents = directory.parent().ok_or_else(|| {
        SubagentError::Persistence(format!(
            "subagent store has no parent directory: {}",
            directory.display()
        ))
    })?;
    let subagents_meta = std::fs::symlink_metadata(subagents).map_err(|err| {
        SubagentError::Persistence(format!(
            "cannot stat subagents directory {}: {err}",
            subagents.display()
        ))
    })?;
    if subagents_meta.file_type().is_symlink() || !subagents_meta.is_dir() {
        return Err(SubagentError::Persistence(format!(
            "subagents directory is a symlink or not a directory: {}",
            subagents.display()
        )));
    }
    let dir_meta = std::fs::symlink_metadata(directory).map_err(|err| {
        SubagentError::Persistence(format!(
            "cannot stat subagents root directory {}: {err}",
            directory.display()
        ))
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(SubagentError::Persistence(format!(
            "subagents root directory is a symlink or not a directory: {}",
            directory.display()
        )));
    }

    let entries = std::fs::read_dir(directory).map_err(|err| {
        SubagentError::Persistence(format!(
            "cannot read subagents store directory {}: {err}",
            directory.display()
        ))
    })?;
    for entry in entries {
        let entry = entry.map_err(|err| {
            SubagentError::Persistence(format!(
                "cannot read directory entry in {}: {err}",
                directory.display()
            ))
        })?;
        let entry_path = entry.path();
        let meta = std::fs::symlink_metadata(&entry_path).map_err(|err| {
            SubagentError::Persistence(format!("cannot stat {}: {err}", entry_path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(SubagentError::Persistence(format!(
                "symlink found inside subagents store: {}",
                entry_path.display()
            )));
        }
    }
    Ok(())
}

fn validate_loaded_record(
    store: &SubagentStore,
    meta_path: &Path,
    root_session_id: &str,
    expected_session_id: &str,
    record: &AgentRecord,
) -> Result<(), SubagentError> {
    if record.version != AGENT_RECORD_VERSION {
        return Err(SubagentError::Persistence(format!(
            "unsupported subagent metadata version {} in {}",
            record.version,
            meta_path.display()
        )));
    }
    if record.root_session_id != root_session_id {
        return Err(SubagentError::Persistence(format!(
            "subagent metadata root_session_id '{}' does not match '{root_session_id}' in {}",
            record.root_session_id,
            meta_path.display()
        )));
    }
    if record.session_id != expected_session_id {
        return Err(SubagentError::Persistence(format!(
            "subagent metadata session_id '{}' does not match filename '{expected_session_id}' in {}",
            record.session_id,
            meta_path.display()
        )));
    }
    if record.session_id == root_session_id {
        return Err(SubagentError::Persistence(format!(
            "subagent session_id cannot equal root_session_id in {}",
            meta_path.display()
        )));
    }
    if record.parent_session_id == record.session_id {
        return Err(SubagentError::Persistence(format!(
            "subagent metadata cannot be its own parent in {}",
            meta_path.display()
        )));
    }
    if record.creation_config.version != AGENT_RECORD_VERSION {
        return Err(SubagentError::Persistence(format!(
            "unsupported creation_config version {} in {}",
            record.creation_config.version,
            meta_path.display()
        )));
    }

    AgentPath::validate_task_name(&record.task_name).map_err(|err| {
        SubagentError::Persistence(format!(
            "invalid task_name in {}: {err}",
            meta_path.display()
        ))
    })?;
    let parsed_path = AgentPath::parse_absolute(&record.canonical_path).map_err(|err| {
        SubagentError::Persistence(format!(
            "invalid canonical_path in {}: {err}",
            meta_path.display()
        ))
    })?;
    if parsed_path.is_root() || parsed_path.task_name() != Some(record.task_name.as_str()) {
        return Err(SubagentError::Persistence(format!(
            "canonical_path '{}' does not match task_name '{}' in {}",
            record.canonical_path,
            record.task_name,
            meta_path.display()
        )));
    }

    if record.snapshot.root_session_id != record.root_session_id
        || record.snapshot.session_id != record.session_id
        || record.snapshot.parent_session_id != record.parent_session_id
        || record.snapshot.canonical_path != record.canonical_path
        || record.snapshot.task_name != record.task_name
        || record.snapshot.role_name != record.role_name
        || record.snapshot.status != record.status
        || record.snapshot.resumable != record.resumable
        || record.snapshot.last_turn_id != record.last_turn_id
    {
        return Err(SubagentError::Persistence(format!(
            "subagent snapshot fields disagree with record '{}' in {}",
            record.session_id,
            meta_path.display()
        )));
    }

    if record.history_only
        && (matches!(
            record.status,
            AgentStatus::PendingInit | AgentStatus::Running
        ) || record.resumable
            || record.snapshot.resumable
            || record.snapshot.resident)
    {
        return Err(SubagentError::Persistence(format!(
            "history-only subagent '{}' cannot be runnable or resumable in {}",
            record.session_id,
            meta_path.display()
        )));
    }

    if let Some(ref session_path) = record.snapshot.session_path {
        store.checked_transcript_path(Path::new(session_path))?;
    } else {
        let valid_without_transcript = matches!(record.status, AgentStatus::PendingInit)
            || (record.status == AgentStatus::Interrupted
                && !record.resumable
                && record.reload_failure.is_none()
                && record.snapshot.reload_failure.is_none())
            || (record.status == AgentStatus::Shutdown && !record.resumable);
        if !valid_without_transcript {
            return Err(SubagentError::Persistence(format!(
                "subagent '{}' is missing its session_path in {}",
                record.session_id,
                meta_path.display()
            )));
        }
    }

    Ok(())
}

fn validate_tree_graph(
    store_dir: &Path,
    root_session_id: &str,
    records: &[AgentRecord],
) -> Result<(), SubagentError> {
    let mut by_session: HashMap<&str, usize> = HashMap::with_capacity(records.len());
    let mut seen_paths: HashSet<&str> = HashSet::with_capacity(records.len());

    for (idx, record) in records.iter().enumerate() {
        if by_session.insert(record.session_id.as_str(), idx).is_some() {
            return Err(SubagentError::Persistence(format!(
                "duplicate subagent session_id '{}' in {}",
                record.session_id,
                store_dir.display()
            )));
        }
        if !seen_paths.insert(record.canonical_path.as_str()) {
            return Err(SubagentError::Persistence(format!(
                "duplicate subagent canonical_path '{}' in {}",
                record.canonical_path,
                store_dir.display()
            )));
        }
    }

    // 0 = unvisited, 1 = visiting, 2 = verified reachable from root_session_id
    let mut visit_state = vec![0u8; records.len()];
    for start in 0..records.len() {
        if visit_state[start] == 2 {
            continue;
        }
        let mut chain = Vec::new();
        let mut cursor = start;
        loop {
            if visit_state[cursor] == 2 {
                break;
            }
            if visit_state[cursor] == 1 {
                return Err(SubagentError::Persistence(format!(
                    "cycle detected in subagent parent graph at '{}' in {}",
                    records[cursor].session_id,
                    store_dir.display()
                )));
            }
            visit_state[cursor] = 1;
            chain.push(cursor);

            let parent_id = records[cursor].parent_session_id.as_str();
            if parent_id == root_session_id {
                break;
            }
            let Some(&parent_idx) = by_session.get(parent_id) else {
                return Err(SubagentError::Persistence(format!(
                    "subagent '{}' references missing parent_session_id '{}' in {}",
                    records[cursor].session_id,
                    parent_id,
                    store_dir.display()
                )));
            };
            cursor = parent_idx;
        }
        for idx in chain {
            visit_state[idx] = 2;
        }
    }

    for record in records {
        let expected_path = if record.parent_session_id == root_session_id {
            format!("/root/{}", record.task_name)
        } else {
            let parent_idx = by_session[record.parent_session_id.as_str()];
            format!(
                "{}/{}",
                records[parent_idx].canonical_path, record.task_name
            )
        };
        if record.canonical_path != expected_path {
            return Err(SubagentError::Persistence(format!(
                "subagent '{}' canonical_path '{}' does not match expected '{expected_path}' in {}",
                record.session_id,
                record.canonical_path,
                store_dir.display()
            )));
        }
    }

    Ok(())
}

/// Resolves persisted config and, for `fork_turns = "all"`, validates and attaches the
/// write-once `<session_id>.fork_surface.json` sidecar (mapping missing/corrupt/mismatched
/// sidecars to [`ReloadConfigError::MissingForkSurface`]).
pub(crate) async fn resolve_record_with_fork_surface(
    store: &SubagentStore,
    record: &AgentRecord,
    resolver: &dyn ChildConfigResolver,
) -> Result<ChildSessionConfig, ReloadConfigError> {
    let mut cfg = resolver.resolve(&record.creation_config).await?;
    if record.fork_turns == ForkTurns::All {
        let expected_path = store
            .fork_surface_path(&record.session_id)
            .map_err(|_| ReloadConfigError::MissingForkSurface)?;
        if let Some(ref persisted_path) = record.creation_config.fork_surface_path {
            if persisted_path != &expected_path {
                return Err(ReloadConfigError::MissingForkSurface);
            }
        }
        let surface = store
            .read_fork_surface(&record.session_id)
            .map_err(|_| ReloadConfigError::MissingForkSurface)?;
        cfg.thinking_level = surface.effective_thinking_level;
        cfg.fork_surface = Some(surface);
    }
    Ok(cfg)
}

async fn normalize_recovered(
    store: &SubagentStore,
    record: &mut AgentRecord,
    resolver: &dyn ChildConfigResolver,
) {
    let original_status = record.status;
    let original_resumable = record.resumable;
    let original_failure = record.reload_failure;
    let original_tombstone = record.uninitialized_tombstone;

    record.snapshot.resident = false;

    if record.history_only {
        record.resumable = false;
        record.snapshot.resumable = false;
        record.reload_failure = None;
        record.snapshot.reload_failure = None;
        return;
    }

    if original_status == AgentStatus::PendingInit {
        record.uninitialized_tombstone = true;
    }

    match record.status {
        AgentStatus::PendingInit | AgentStatus::Running => {
            record.status = AgentStatus::Interrupted;
            record.snapshot.status = AgentStatus::Interrupted;
        }
        AgentStatus::Completed | AgentStatus::Errored | AgentStatus::Interrupted => {}
        AgentStatus::Shutdown => {
            record.resumable = false;
            record.snapshot.resumable = false;
            if record.status != original_status || record.resumable != original_resumable {
                record.updated_at = utc_now();
            }
            return;
        }
    }

    if record.uninitialized_tombstone {
        record.resumable = false;
        record.snapshot.resumable = false;
        record.reload_failure = None;
        record.snapshot.reload_failure = None;
    } else if record.snapshot.session_path.is_some() {
        let check = match resolve_record_with_fork_surface(store, record, resolver).await {
            Ok(cfg) => resolver.preflight_runtime(&cfg),
            Err(err) => Err(err),
        };
        match check {
            Ok(()) => {
                record.resumable = true;
                record.snapshot.resumable = true;
                record.reload_failure = None;
                record.snapshot.reload_failure = None;
            }
            Err(err) => {
                record.resumable = false;
                record.snapshot.resumable = false;
                record.reload_failure = Some(err);
                record.snapshot.reload_failure = Some(err.as_str().to_string());
            }
        }
    } else {
        record.resumable = false;
        record.snapshot.resumable = false;
    }

    if record.status != original_status
        || record.resumable != original_resumable
        || record.reload_failure != original_failure
        || record.uninitialized_tombstone != original_tombstone
    {
        record.updated_at = utc_now();
    }
}

fn utc_now() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use agent::PromptProfile;
    use async_trait::async_trait;
    use protocol::{ApiBackend, AuthScheme};
    use sampler::EndpointUpdate;
    use skills::{DiscoveryRoots, SkillsConfig};
    use tools::{
        AgentSnapshot, AgentStatus, ForkTurns, SessionPolicy, SubagentError, ToolScope, WaitBounds,
    };

    use super::*;
    use crate::session::RouteSnapshot;
    use crate::subagents::config::{
        default_child_role, ChildConfigResolver, ChildSessionConfig, ConfigRef, ConfigSourceRef,
        PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings,
        PersistedSessionPolicy, ReloadConfigError, DEFAULT_MAX_RESIDENT_SUBAGENTS,
    };
    use crate::subagents::store::{AgentRecord, SubagentStore};
    use crate::subagents::taint::{TurnEffectKind, TurnEffectRecord, TurnEffectState};

    struct NoopResolver;

    #[async_trait]
    impl ChildConfigResolver for NoopResolver {
        async fn resolve(
            &self,
            saved: &PersistedChildConfig,
        ) -> Result<ChildSessionConfig, ReloadConfigError> {
            Ok(child_session_config_from_saved(saved))
        }
    }

    struct FailingResolver {
        err: ReloadConfigError,
        fail_for_selectors: Mutex<HashSet<String>>,
    }

    impl FailingResolver {
        fn for_selector(selector: &str, err: ReloadConfigError) -> Self {
            let mut set = HashSet::new();
            set.insert(selector.to_string());
            Self {
                err,
                fail_for_selectors: Mutex::new(set),
            }
        }
    }

    #[async_trait]
    impl ChildConfigResolver for FailingResolver {
        async fn resolve(
            &self,
            saved: &PersistedChildConfig,
        ) -> Result<ChildSessionConfig, ReloadConfigError> {
            if self
                .fail_for_selectors
                .lock()
                .unwrap()
                .contains(&saved.provider.selector)
            {
                return Err(self.err);
            }
            Ok(child_session_config_from_saved(saved))
        }
    }

    fn test_route_snapshot(selector: &str) -> RouteSnapshot {
        let endpoint = EndpointUpdate {
            base_url: "https://test.example/v1".to_string(),
            api_key: None,
            api_backend: ApiBackend::ChatCompletions,
            auth_scheme: AuthScheme::None,
            headers: Vec::new(),
            header_values: Default::default(),
            command_cwd: None,
            query_params: Vec::new(),
            model: selector.to_string(),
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
        };
        RouteSnapshot {
            route_name: selector.to_string(),
            model_id: selector.to_string(),
            endpoint,
            parallel_tool_calls: None,
            reasoning: false,
            startup_thinking: None,
            thinking_map: BTreeMap::new(),
        }
    }

    fn test_persisted_config(cwd: &Path, selector: &str) -> PersistedChildConfig {
        let route = test_route_snapshot(selector);
        let profile = PromptProfile::default();
        let policy = SessionPolicy::default();
        let role = default_child_role();
        PersistedChildConfig {
            version: AGENT_RECORD_VERSION,
            cwd: cwd.to_path_buf(),
            definition: PersistedAgentDefinition::from_prompt_profile(&profile),
            policy: PersistedSessionPolicy::from_policy(&policy),
            skills: SkillsConfig::default(),
            discovery_roots: DiscoveryRoots::default(),
            auto_compact_threshold_percent: 85,
            max_turns: 100,
            route: PersistedRouteSettings::from_route(&route, None),
            provider: ConfigRef {
                source: ConfigSourceRef::Ephemeral,
                selector: selector.to_string(),
                revision: "rev-1".to_string(),
            },
            mcp: BTreeMap::new(),
            credential_refs: Vec::new(),
            role_name: role.name,
            role_instructions: role.instructions,
            effective_tool_scope: ToolScope::All,
            tools_config: tools::ToolsConfig::default(),
            can_delegate: true,
            can_background_bash: true,
            fork_turns: ForkTurns::All,
            output: None,
            fork_surface_path: None,
            wait_bounds: WaitBounds::default(),
            max_resident_subagents: DEFAULT_MAX_RESIDENT_SUBAGENTS,
        }
    }

    fn write_test_fork_surface(store: &SubagentStore, record: &AgentRecord) {
        let surface = crate::subagents::config::ForkRequestSurface {
            origins: None,
            effective_system_prompt: "SYSTEM".to_string(),
            system_spans: Vec::new(),
            tool_specs: Vec::new(),
            inherited_environment_context: Some(
                "<environment_context>env</environment_context>".to_string(),
            ),
            effective_route: record.creation_config.route.clone(),
            effective_thinking_level: record.creation_config.route.thinking_level,
        };
        store
            .write_fork_surface(&record.session_id, &surface)
            .unwrap();
    }

    fn child_session_config_from_saved(saved: &PersistedChildConfig) -> ChildSessionConfig {
        let route = test_route_snapshot(&saved.provider.selector);
        ChildSessionConfig {
            cwd: saved.cwd.clone(),
            prompt_profile: saved.definition.to_prompt_profile().unwrap(),
            route: route.clone(),
            routes: vec![route],
            thinking_level: saved.route.thinking_level,
            policy: saved.policy.to_policy().unwrap(),
            mcp_servers: BTreeMap::new(),
            skills: saved.skills.clone(),
            discovery_roots: saved.discovery_roots.clone(),
            auto_compact_threshold_percent: saved.auto_compact_threshold_percent,
            max_turns: saved.max_turns,
            role: saved.to_role(),
            effective_tool_scope: saved.effective_tool_scope.clone(),
            can_background_bash: saved.can_background_bash,
            service_handoff: false,
            initial_items: None,
            fork_surface: None,
            reload_spec: saved.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_record(
        root_session_id: &str,
        session_id: &str,
        parent_session_id: &str,
        canonical_path: &str,
        task_name: &str,
        status: AgentStatus,
        resumable: bool,
        session_path: Option<PathBuf>,
        cwd: &Path,
        selector: &str,
    ) -> AgentRecord {
        let session_path_str = session_path.map(|p| p.display().to_string());
        AgentRecord {
            history_only: false,
            version: AGENT_RECORD_VERSION,
            root_session_id: root_session_id.to_string(),
            session_id: session_id.to_string(),
            parent_session_id: parent_session_id.to_string(),
            canonical_path: canonical_path.to_string(),
            task_name: task_name.to_string(),
            role_name: "default".to_string(),
            fork_turns: ForkTurns::All,
            last_turn_id: Some("turn-1".to_string()),
            turn_effects: Vec::new(),
            status,
            resumable,
            reload_failure: None,
            creation_config: test_persisted_config(cwd, selector),
            snapshot: AgentSnapshot {
                root_session_id: root_session_id.to_string(),
                session_id: session_id.to_string(),
                parent_session_id: parent_session_id.to_string(),
                canonical_path: canonical_path.to_string(),
                task_name: task_name.to_string(),
                role_name: "default".to_string(),
                status,
                resident: true,
                resumable,
                last_turn_id: Some("turn-1".to_string()),
                active_turn_id: None,
                message: None,
                result_truncated: false,
                session_path: session_path_str,
                reload_failure: None,
                task_line: None,
                activity_name: None,
                activity_summary: None,
                segment_started_at: None,
                segment_elapsed_ms: None,
                waiting_for_approval: false,
            },
            created_at: "2026-11-24T00:00:00.000Z".to_string(),
            updated_at: "2026-11-24T00:00:00.000Z".to_string(),
            last_used_seq: 1,
            persist_seq: 0,
            uninitialized_tombstone: false,
            undelivered_result_reason: None,
            last_turn_full_message: None,
            last_turn_background_report: None,
            last_turn_full_truncated: false,
        }
    }

    #[tokio::test]
    async fn boot_rejects_unsupported_metadata_version_cycles_path_mismatch_and_symlinks_while_ignoring_chat_usage_sidecars(
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        std::fs::write(&root_path, "{\"schema_version\":4}\n").unwrap();
        let sub_dir = dir.path().join("subagents").join("root-1");
        std::fs::create_dir_all(&sub_dir).unwrap();

        let id_a = "0193a2b4-1234-7000-8000-000000000001";
        let id_b = "0193a2b4-1234-7000-8000-000000000002";

        // 1. Valid chat usage sidecar `<session_id>.jsonl.meta.json` MUST be skipped (not treated as corrupt agent meta).
        std::fs::write(
            sub_dir.join(format!("{id_a}.jsonl.meta.json")),
            "{\"schema_version\":2}",
        )
        .unwrap();
        let ok = SubagentBoot::load(root_path.clone(), &NoopResolver)
            .await
            .unwrap();
        assert!(ok.records.is_empty());
        assert_eq!(ok.sessions_dir(), ok.store.directory());
        assert!(SubagentBoot::empty(ok.store.clone()).records.is_empty());

        // Malformed `.jsonl.meta.json` (non-session-id stem) MUST fail explicitly with Persistence.
        let bogus_sidecar = sub_dir.join("not-a-session-id.jsonl.meta.json");
        std::fs::write(&bogus_sidecar, "{\"schema_version\":2}").unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&bogus_sidecar).unwrap();

        // 2. Unsupported subagent metadata version MUST fail explicitly with Persistence.
        let meta_a = sub_dir.join(format!("{id_a}.meta.json"));
        std::fs::write(&meta_a, "{\"version\":99}").unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();

        let malformed_meta = sub_dir.join("malformed-id.meta.json");
        std::fs::write(&malformed_meta, "{}").unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&malformed_meta).unwrap();

        // 3a. Parent cycle (a -> b -> a) -> Err(Persistence).
        let tx_a = sub_dir.join(format!("{id_a}.jsonl"));
        let tx_b = sub_dir.join(format!("{id_b}.jsonl"));
        std::fs::write(&tx_a, "{\"schema_version\":4}\n").unwrap();
        std::fs::write(&tx_b, "{\"schema_version\":4}\n").unwrap();

        let rec_a = make_record(
            "root-1",
            id_a,
            id_b,
            "/root/a",
            "a",
            AgentStatus::Completed,
            true,
            Some(tx_a.clone()),
            dir.path(),
            "test-model",
        );
        let rec_b = make_record(
            "root-1",
            id_b,
            id_a,
            "/root/a/b",
            "b",
            AgentStatus::Completed,
            true,
            Some(tx_b.clone()),
            dir.path(),
            "test-model",
        );
        std::fs::write(&meta_a, serde_json::to_vec(&rec_a).unwrap()).unwrap();
        let meta_b = sub_dir.join(format!("{id_b}.meta.json"));
        std::fs::write(&meta_b, serde_json::to_vec(&rec_b).unwrap()).unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();
        std::fs::remove_file(&meta_b).unwrap();

        // 3b. Path mismatch ("/root/wrong" under "/root" + "build") -> Err(Persistence).
        let mismatch = make_record(
            "root-1",
            id_a,
            "root-1",
            "/root/wrong",
            "build",
            AgentStatus::Completed,
            true,
            Some(tx_a.clone()),
            dir.path(),
            "test-model",
        );
        std::fs::write(&meta_a, serde_json::to_vec(&mismatch).unwrap()).unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();

        // 3c. Duplicate canonical_path across two sessions -> Err(Persistence).
        let dup_a = make_record(
            "root-1",
            id_a,
            "root-1",
            "/root/build",
            "build",
            AgentStatus::Completed,
            true,
            Some(tx_a.clone()),
            dir.path(),
            "test-model",
        );
        let dup_b = make_record(
            "root-1",
            id_b,
            "root-1",
            "/root/build",
            "build",
            AgentStatus::Completed,
            true,
            Some(tx_b.clone()),
            dir.path(),
            "test-model",
        );
        std::fs::write(&meta_a, serde_json::to_vec(&dup_a).unwrap()).unwrap();
        std::fs::write(&meta_b, serde_json::to_vec(&dup_b).unwrap()).unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();
        std::fs::remove_file(&meta_b).unwrap();

        // 3d. Root session mismatch -> Err(Persistence).
        let wrong_root = make_record(
            "other-root",
            id_a,
            "other-root",
            "/root/build",
            "build",
            AgentStatus::Completed,
            true,
            Some(tx_a.clone()),
            dir.path(),
            "test-model",
        );
        std::fs::write(&meta_a, serde_json::to_vec(&wrong_root).unwrap()).unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();

        // 3e. Snapshot last_turn_id mismatch -> Err(Persistence).
        let mut turn_mismatch = make_record(
            "root-1",
            id_a,
            "root-1",
            "/root/build",
            "build",
            AgentStatus::Completed,
            true,
            Some(tx_a.clone()),
            dir.path(),
            "test-model",
        );
        turn_mismatch.snapshot.last_turn_id = Some("different-turn".to_string());
        std::fs::write(&meta_a, serde_json::to_vec(&turn_mismatch).unwrap()).unwrap();
        assert!(matches!(
            SubagentBoot::load(root_path.clone(), &NoopResolver).await,
            Err(SubagentError::Persistence(_))
        ));
        std::fs::remove_file(&meta_a).unwrap();

        // 4. On unix, symlink inside subagents/root-1/ -> Err(Persistence).
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.txt");
            std::fs::write(&outside, "secret").unwrap();
            let link_path = sub_dir.join("evil-link");
            std::os::unix::fs::symlink(&outside, &link_path).unwrap();
            assert!(matches!(
                SubagentBoot::load(root_path.clone(), &NoopResolver).await,
                Err(SubagentError::Persistence(_))
            ));
            std::fs::remove_file(&link_path).unwrap();

            // Symlinked subagents/<root> dir -> Err(Persistence).
            let real_sub_dir = dir.path().join("real-sub-dir");
            std::fs::create_dir_all(&real_sub_dir).unwrap();
            std::fs::remove_dir_all(&sub_dir).unwrap();
            std::os::unix::fs::symlink(&real_sub_dir, &sub_dir).unwrap();
            assert!(matches!(
                SubagentBoot::load(root_path.clone(), &NoopResolver).await,
                Err(SubagentError::Persistence(_))
            ));
        }
    }

    #[tokio::test]
    async fn boot_marks_running_as_interrupted_and_keeps_interrupted_resumable() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        std::fs::write(&root_path, "{\"schema_version\":4}\n").unwrap();
        let store = SubagentStore::open(&root_path).unwrap();

        let id_pending = "0193a2b4-1234-7000-8000-000000000010";
        let id_running_ok = "0193a2b4-1234-7000-8000-000000000011";
        let id_running_fail = "0193a2b4-1234-7000-8000-000000000012";
        let id_completed = "0193a2b4-1234-7000-8000-000000000013";
        let id_errored = "0193a2b4-1234-7000-8000-000000000014";
        let id_interrupted = "0193a2b4-1234-7000-8000-000000000015";
        let id_shutdown = "0193a2b4-1234-7000-8000-000000000016";
        let id_grandchild = "0193a2b4-1234-7000-8000-000000000017";

        let tx_for = |id: &str| -> PathBuf {
            let p = store.directory().join(format!("{id}.jsonl"));
            std::fs::write(&p, "{\"schema_version\":4}\n").unwrap();
            p
        };

        // 1. PendingInit without transcript -> Interrupted, resumable = false
        let rec_pending = make_record(
            "root-1",
            id_pending,
            "root-1",
            "/root/pending",
            "pending",
            AgentStatus::PendingInit,
            false,
            None,
            dir.path(),
            "ok-model",
        );

        // 2. Running with transcript (resolver succeeds) -> Interrupted, resumable = true
        let tx_running_ok = tx_for(id_running_ok);
        let rec_running_ok = make_record(
            "root-1",
            id_running_ok,
            "root-1",
            "/root/run_ok",
            "run_ok",
            AgentStatus::Running,
            true,
            Some(tx_running_ok.clone()),
            dir.path(),
            "ok-model",
        );

        // 3. Running with transcript (resolver fails) -> Interrupted, resumable = false + reload_failure, session_path kept
        let tx_running_fail = tx_for(id_running_fail);
        let rec_running_fail = make_record(
            "root-1",
            id_running_fail,
            "root-1",
            "/root/run_fail",
            "run_fail",
            AgentStatus::Running,
            true,
            Some(tx_running_fail.clone()),
            dir.path(),
            "broken-model",
        );

        // 4. Completed / Errored / Interrupted -> keep resumable = true when resolver succeeds
        let rec_completed = make_record(
            "root-1",
            id_completed,
            "root-1",
            "/root/done",
            "done",
            AgentStatus::Completed,
            true,
            Some(tx_for(id_completed)),
            dir.path(),
            "ok-model",
        );
        let rec_errored = make_record(
            "root-1",
            id_errored,
            "root-1",
            "/root/err",
            "err",
            AgentStatus::Errored,
            true,
            Some(tx_for(id_errored)),
            dir.path(),
            "ok-model",
        );
        let mut rec_interrupted = make_record(
            "root-1",
            id_interrupted,
            "root-1",
            "/root/intr",
            "intr",
            AgentStatus::Interrupted,
            true,
            Some(tx_for(id_interrupted)),
            dir.path(),
            "ok-model",
        );
        rec_interrupted.turn_effects.push(TurnEffectRecord {
            session_id: id_interrupted.to_string(),
            turn_id: "wake-1".to_string(),
            tool_call_id: "call-1".to_string(),
            kind: TurnEffectKind::SpawnAgent,
            state: TurnEffectState::Accepted,
        });

        // 5. Shutdown -> stays Shutdown, resumable = false (even with broken selector)
        let rec_shutdown = make_record(
            "root-1",
            id_shutdown,
            "root-1",
            "/root/shut",
            "shut",
            AgentStatus::Shutdown,
            true,
            Some(tx_for(id_shutdown)),
            dir.path(),
            "broken-model",
        );

        // 6. Grandchild under /root/done
        let rec_grandchild = make_record(
            "root-1",
            id_grandchild,
            id_completed,
            "/root/done/leaf",
            "leaf",
            AgentStatus::Completed,
            true,
            Some(tx_for(id_grandchild)),
            dir.path(),
            "ok-model",
        );

        for rec in [
            &rec_pending,
            &rec_running_ok,
            &rec_running_fail,
            &rec_completed,
            &rec_errored,
            &rec_interrupted,
            &rec_shutdown,
            &rec_grandchild,
        ] {
            write_test_fork_surface(&store, rec);
            store.write_record(rec).unwrap();
        }

        let resolver =
            FailingResolver::for_selector("broken-model", ReloadConfigError::ConfigChanged);
        let boot = SubagentBoot::load(root_path.clone(), &resolver)
            .await
            .unwrap();
        assert_eq!(boot.records.len(), 8);

        let by_id = |id: &str| {
            boot.records
                .iter()
                .find(|r| r.session_id == id)
                .unwrap()
                .clone()
        };

        let pending = by_id(id_pending);
        assert_eq!(pending.status, AgentStatus::Interrupted);
        assert!(!pending.resumable);
        assert!(!pending.snapshot.resident);
        assert_eq!(pending.snapshot.status, AgentStatus::Interrupted);
        assert!(!pending.snapshot.resumable);

        let run_ok = by_id(id_running_ok);
        assert_eq!(run_ok.status, AgentStatus::Interrupted);
        assert!(run_ok.resumable);
        assert!(run_ok.reload_failure.is_none());
        assert!(!run_ok.snapshot.resident);
        assert_eq!(
            run_ok.snapshot.session_path.as_deref(),
            Some(tx_running_ok.to_string_lossy().as_ref())
        );

        let run_fail = by_id(id_running_fail);
        assert_eq!(run_fail.status, AgentStatus::Interrupted);
        assert!(!run_fail.resumable);
        assert_eq!(
            run_fail.reload_failure,
            Some(ReloadConfigError::ConfigChanged)
        );
        assert_eq!(
            run_fail.snapshot.reload_failure.as_deref(),
            Some("config_changed")
        );
        assert_eq!(
            run_fail.snapshot.session_path.as_deref(),
            Some(tx_running_fail.to_string_lossy().as_ref())
        );

        assert_eq!(by_id(id_completed).status, AgentStatus::Completed);
        assert!(by_id(id_completed).resumable);
        assert_eq!(by_id(id_errored).status, AgentStatus::Errored);
        assert!(by_id(id_errored).resumable);

        let intr = by_id(id_interrupted);
        assert_eq!(intr.status, AgentStatus::Interrupted);
        assert!(intr.resumable);
        assert_eq!(intr.turn_effects.len(), 1);
        assert_eq!(intr.turn_effects[0].state, TurnEffectState::Accepted);

        let shut = by_id(id_shutdown);
        assert_eq!(shut.status, AgentStatus::Shutdown);
        assert!(!shut.resumable);
        assert!(!shut.snapshot.resumable);

        let leaf = by_id(id_grandchild);
        assert_eq!(leaf.canonical_path, "/root/done/leaf");
        assert!(leaf.resumable);

        // Reopen a second time: PendingInit tombstone + persisted reload_failure + turn_effects must reload cleanly.
        let boot2 = SubagentBoot::load(root_path, &NoopResolver).await.unwrap();
        assert_eq!(boot2.records.len(), 8);
        let run_fail_recovered = boot2
            .records
            .iter()
            .find(|r| r.session_id == id_running_fail)
            .unwrap();
        assert!(run_fail_recovered.resumable);
        assert!(run_fail_recovered.reload_failure.is_none());
        let intr2 = boot2
            .records
            .iter()
            .find(|r| r.session_id == id_interrupted)
            .unwrap();
        assert_eq!(intr2.turn_effects, intr.turn_effects);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_pending_init_with_staged_transcript_is_not_resumable_and_preflight_checked() {
        struct PreflightFailResolver;

        #[async_trait]
        impl ChildConfigResolver for PreflightFailResolver {
            async fn resolve(
                &self,
                saved: &PersistedChildConfig,
            ) -> Result<ChildSessionConfig, ReloadConfigError> {
                Ok(child_session_config_from_saved(saved))
            }

            fn preflight_runtime(&self, cfg: &ChildSessionConfig) -> Result<(), ReloadConfigError> {
                if cfg.route.model_id == "preflight-broken" {
                    return Err(ReloadConfigError::CredentialMissing);
                }
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();

        let id_pending_staged = "0193a2b4-1234-7000-8000-000000000301";
        let id_preflight_fail = "0193a2b4-1234-7000-8000-000000000302";

        let tx_pending = store.directory().join(format!("{id_pending_staged}.jsonl"));
        std::fs::write(&tx_pending, b"{}\n").unwrap();
        let rec_pending = make_record(
            "root-1",
            id_pending_staged,
            "root-1",
            "/root/staged",
            "staged",
            AgentStatus::PendingInit,
            false,
            Some(tx_pending),
            dir.path(),
            "ok-model",
        );

        let tx_preflight = store.directory().join(format!("{id_preflight_fail}.jsonl"));
        std::fs::write(&tx_preflight, b"{}\n").unwrap();
        let rec_preflight = make_record(
            "root-1",
            id_preflight_fail,
            "root-1",
            "/root/preflight",
            "preflight",
            AgentStatus::Completed,
            true,
            Some(tx_preflight),
            dir.path(),
            "preflight-broken",
        );

        write_test_fork_surface(&store, &rec_preflight);
        store.write_record(&rec_pending).unwrap();
        store.write_record(&rec_preflight).unwrap();

        let boot = SubagentBoot::load(root_path, &PreflightFailResolver)
            .await
            .unwrap();
        let pending = boot
            .records
            .iter()
            .find(|r| r.session_id == id_pending_staged)
            .unwrap();
        assert_eq!(pending.status, AgentStatus::Interrupted);
        assert!(
            !pending.resumable,
            "PendingInit with staged .jsonl must never become resumable on recovery"
        );
        assert!(!pending.snapshot.resumable);

        let preflight = boot
            .records
            .iter()
            .find(|r| r.session_id == id_preflight_fail)
            .unwrap();
        assert!(!preflight.resumable);
        assert_eq!(
            preflight.reload_failure,
            Some(ReloadConfigError::CredentialMissing)
        );
        assert_eq!(
            preflight.snapshot.reload_failure.as_deref(),
            Some("credential_missing")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_legitimate_interrupted_record_runs_resolve_and_preflight_unlike_uninitialized_tombstone(
    ) {
        struct PreflightFailResolver;

        #[async_trait]
        impl ChildConfigResolver for PreflightFailResolver {
            async fn resolve(
                &self,
                saved: &PersistedChildConfig,
            ) -> Result<ChildSessionConfig, ReloadConfigError> {
                Ok(child_session_config_from_saved(saved))
            }

            fn preflight_runtime(&self, cfg: &ChildSessionConfig) -> Result<(), ReloadConfigError> {
                if cfg.route.model_id == "preflight-broken" {
                    return Err(ReloadConfigError::CredentialMissing);
                }
                Ok(())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();

        let id_intr_ok = "0193a2b4-1234-7000-8000-000000000401";
        let id_intr_bad = "0193a2b4-1234-7000-8000-000000000402";

        let tx_ok = store.directory().join(format!("{id_intr_ok}.jsonl"));
        std::fs::write(&tx_ok, b"{}\n").unwrap();
        let rec_intr_ok = make_record(
            "root-1",
            id_intr_ok,
            "root-1",
            "/root/intr_ok",
            "intr_ok",
            AgentStatus::Interrupted,
            false,
            Some(tx_ok),
            dir.path(),
            "ok-model",
        );

        let tx_bad = store.directory().join(format!("{id_intr_bad}.jsonl"));
        std::fs::write(&tx_bad, b"{}\n").unwrap();
        let rec_intr_bad = make_record(
            "root-1",
            id_intr_bad,
            "root-1",
            "/root/intr_bad",
            "intr_bad",
            AgentStatus::Interrupted,
            false,
            Some(tx_bad),
            dir.path(),
            "preflight-broken",
        );

        write_test_fork_surface(&store, &rec_intr_ok);
        write_test_fork_surface(&store, &rec_intr_bad);
        store.write_record(&rec_intr_ok).unwrap();
        store.write_record(&rec_intr_bad).unwrap();

        let boot = SubagentBoot::load(root_path, &PreflightFailResolver)
            .await
            .unwrap();
        let intr_ok = boot
            .records
            .iter()
            .find(|r| r.session_id == id_intr_ok)
            .unwrap();
        assert!(!intr_ok.uninitialized_tombstone);
        assert!(
            intr_ok.resumable,
            "legitimate Interrupted record with valid transcript and uninitialized_tombstone=false must resolve to resumable=true"
        );
        assert!(intr_ok.snapshot.resumable);
        assert!(intr_ok.reload_failure.is_none());

        let intr_bad = boot
            .records
            .iter()
            .find(|r| r.session_id == id_intr_bad)
            .unwrap();
        assert!(!intr_bad.uninitialized_tombstone);
        assert!(!intr_bad.resumable);
        assert_eq!(
            intr_bad.reload_failure,
            Some(ReloadConfigError::CredentialMissing),
            "legitimate Interrupted record failing preflight must report reload_failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn boot_missing_or_corrupt_fork_surface_maps_to_missing_fork_surface() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let store = SubagentStore::open(&root_path).unwrap();

        let id_missing = "0193a2b4-1234-7000-8000-000000000501";
        let id_corrupt = "0193a2b4-1234-7000-8000-000000000502";

        let tx_missing = store.directory().join(format!("{id_missing}.jsonl"));
        let tx_corrupt = store.directory().join(format!("{id_corrupt}.jsonl"));
        std::fs::write(&tx_missing, b"{}\n").unwrap();
        std::fs::write(&tx_corrupt, b"{}\n").unwrap();

        let rec_missing = make_record(
            "root-1",
            id_missing,
            "root-1",
            "/root/missing",
            "missing",
            AgentStatus::Completed,
            true,
            Some(tx_missing),
            dir.path(),
            "ok-model",
        );
        let rec_corrupt = make_record(
            "root-1",
            id_corrupt,
            "root-1",
            "/root/corrupt",
            "corrupt",
            AgentStatus::Completed,
            true,
            Some(tx_corrupt),
            dir.path(),
            "ok-model",
        );
        store.write_record(&rec_missing).unwrap();
        store.write_record(&rec_corrupt).unwrap();
        let corrupt_path = store.fork_surface_path(id_corrupt).unwrap();
        std::fs::write(&corrupt_path, b"{not valid json").unwrap();

        let boot = SubagentBoot::load(root_path, &NoopResolver).await.unwrap();
        for id in [id_missing, id_corrupt] {
            let rec = boot.records.iter().find(|r| r.session_id == id).unwrap();
            assert!(!rec.resumable);
            assert_eq!(
                rec.reload_failure,
                Some(ReloadConfigError::MissingForkSurface)
            );
            assert_eq!(
                rec.snapshot.reload_failure.as_deref(),
                Some("missing_fork_surface")
            );
        }
    }

    struct BootLogVisitor(String);

    impl tracing::field::Visit for BootLogVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value:?}", field.name()));
        }

        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            self.0.push_str(&format!("{}={value}", field.name()));
        }
    }

    struct BootLogSubscriber(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::Subscriber for BootLogSubscriber {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }

        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            let mut visitor = BootLogVisitor(String::new());
            event.record(&mut visitor);
            self.0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(visitor.0);
        }

        fn enter(&self, _: &tracing::span::Id) {}

        fn exit(&self, _: &tracing::span::Id) {}
    }

    #[test]
    fn boot_persistence_failure_logs_and_returns_reason_and_path() {
        let dir = tempfile::tempdir().unwrap();
        let root_path = dir.path().join("root-1.jsonl");
        let sub_dir = dir.path().join("subagents").join("root-1");
        std::fs::create_dir_all(&sub_dir).unwrap();
        let bad_meta = sub_dir.join("malformed-id.meta.json");
        std::fs::write(&bad_meta, "{}").unwrap();

        let logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = BootLogSubscriber(std::sync::Arc::clone(&logs));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = tracing::subscriber::with_default(subscriber, || {
            rt.block_on(SubagentBoot::load(root_path.clone(), &NoopResolver))
        });

        let err = match result {
            Ok(_) => panic!("expected malformed subagent metadata filename to fail"),
            Err(err) => err,
        };
        let detail = match &err {
            SubagentError::Persistence(detail) => detail.clone(),
            other => panic!("expected Persistence error, got {other:?}"),
        };
        assert!(
            detail.contains("malformed subagent session id in metadata filename"),
            "{detail}"
        );
        assert!(detail.contains(&bad_meta.display().to_string()), "{detail}");
        assert!(err.to_string().contains(&detail), "{err}");

        let recorded = logs.lock().unwrap_or_else(|p| p.into_inner());
        assert!(
            recorded.iter().any(|entry| entry.contains(&detail)),
            "expected tracing::warn! with `{detail}`, got: {recorded:?}"
        );
    }
}
