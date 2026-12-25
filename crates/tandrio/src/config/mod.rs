use std::path::{Path, PathBuf};

use sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT;

use crate::cli::Cli;

mod acp;
mod diagnostic;
mod document;
pub(crate) use diagnostic::LoadError;
mod env;
mod mcp_servers;
mod models;
mod policy;
mod prompt_cache;
mod providers;
mod schema;
mod small_model;
mod source;
mod subagents;
mod workspace_trust;
mod write;

pub use acp::{load_acp_config, AcpConfig, HelperBinding, WorkspaceProfileConfig};
pub use env::{EnvSnapshot, ProcessEndpointInputs};
pub use models::{
    load_model_catalog, resolve_model_token, resolve_model_token_preferring_provider,
    ModelCapabilities, ModelCatalogEntry, ModelCatalogLoad, ModelTokenError, ResolvedModel,
};
pub use policy::session_policy_from_app_config;
pub use providers::{
    load_process_catalog, load_provider_catalog, ProviderCatalog, ProviderDefinition,
};
pub use schema::{
    emit_startup_config_diagnostic, print_config_error, sanitize_config_diagnostic, AppConfig,
    ConfigDiagnostic, ConfigError, ConfigLocation, ConfigValueOrigin, FollowUpBehavior,
    RunEditCards, ShowTimestamps, StartupConfigDiagnostic, ThemePreference, WorktreeConfig,
    WorktreePreference,
};
pub use workspace_trust::UserWorkspaceTrustSource;
pub(crate) use write::write_startup_selection;
pub(crate) use write::{
    add_mcp_server, new_mcp_http_entry, workspace_choice_pending, write_workspace_choice,
};
pub use write::{
    read_startup_model, write_config_atomic, write_follow_up_behavior, write_model_thinking_level,
    write_skills_disabled, write_small_model, write_top_level_string, write_top_level_u8,
    write_worktree_clone_deps, write_worktree_mode, ConfigWriteError, SkillsDisabledError,
};

use acp::load_acp_document;
pub(crate) use document::ConfigDocument;
pub(crate) use mcp_servers::{parse_one_mcp_server, valid_mcp_server_name};
pub(crate) use models::{
    parse_provider_models, resolved_model_windows, ModelFileEntry, DEFAULT_MODEL,
};
pub(crate) use policy::{resolve_writable_roots, session_policy_for_workspace};
pub(crate) use prompt_cache::{
    resolve_catalog_cache, resolve_catalog_cache_detailed, resolve_prompt_cache,
    resolve_prompt_cache_detailed, route_cache_diagnostic, PromptCacheFailureKind,
};
pub(crate) use providers::{
    available_provider_count, catalog_is_implicit_only, catalog_warning, headers_from_map,
    load_catalog_for_display, load_process_catalog_document, merge_headers, CredentialPolicy,
    CONNECTION_KEYS, DEFAULT_BASE_URL,
};

#[cfg(test)]
pub(crate) use source::ConfigReader;
pub(crate) use source::{ConfigSources, ProviderRequest, RecoveryConfigFiles};

use env::nonempty;
use mcp_servers::parse_mcp_servers;
use models::{resolve_startup, startup_thinking_level, startup_windows, synthesis_model_id};
use providers::{
    apply_process_endpoint_with_doc, catalog_empty_error_with_origin, configured_provider_ids,
    has_connection_key, load_provider_catalog_with_key_and_failures, provider_location_origin,
};
use schema::{
    merge_origins, parse_file, parse_follow_up_behavior, parse_run_edit_cards,
    parse_show_timestamps, parse_theme, parse_tools_config, parse_worktree_config,
    KNOWN_TOP_LEVEL_KEYS,
};
pub(crate) use small_model::resolve_small_model;
use small_model::sanitize_small_model_warning_ident;
use subagents::{ephemeral_origins, parse_subagents_config};

const ENDPOINT_OVERRIDE_NOTICE: &str = "endpoint override applies to provider default";

pub fn config_path(home: &Path) -> PathBuf {
    home.join(".tandrio").join("config.toml")
}

/// Resolve the active Tandrio data directory (`$TANDRIO_HOME` when non-empty,
/// otherwise `<home>/.tandrio`).
pub fn resolve_tandrio_dir(env: &EnvSnapshot, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = env
        .tandrio_home
        .as_ref()
        .filter(|path| !path.as_os_str().is_empty())
    {
        return Some(dir.clone());
    }
    home.map(|dir| dir.join(".tandrio"))
}

/// Resolve the active `config.toml` path respecting `TANDRIO_HOME`.
pub fn resolve_config_path(env: &EnvSnapshot, home: Option<&Path>) -> Option<PathBuf> {
    resolve_tandrio_dir(env, home).map(|dir| dir.join("config.toml"))
}

fn push_warning_unique(warnings: &mut Vec<String>, message: String) {
    if !warnings.contains(&message) {
        warnings.push(message);
    }
}

/// Load config the way `run` does. A file that was actually read keeps its path
/// on provider and MCP origins. A missing file or a path-less load stays ephemeral.
pub fn load_startup_config(
    cli: &Cli,
    env: &EnvSnapshot,
    home: Option<&Path>,
) -> Result<AppConfig, ConfigError> {
    load_startup_for_display(cli, env, home).map_err(LoadError::into_error)
}

pub(crate) fn load_startup_for_display(
    cli: &Cli,
    env: &EnvSnapshot,
    home: Option<&Path>,
) -> Result<AppConfig, LoadError> {
    let Some(path) = resolve_config_path(env, home) else {
        let doc = ConfigDocument::parse(None)?;
        return load_with_source(cli, env, &doc, None);
    };
    let doc = read_startup_document(&path, |path| std::fs::read_to_string(path))?;
    load_with_source(cli, env, &doc, path.parent())
}

/// Load application and ACP settings from a single read of the startup file.
pub(crate) fn load_startup_config_with_acp(
    cli: &Cli,
    env: &EnvSnapshot,
    state_dir: &Path,
) -> Result<(AppConfig, AcpConfig), ConfigError> {
    load_startup_config_with_acp_using(cli, env, state_dir, |path| std::fs::read_to_string(path))
}

fn load_startup_config_with_acp_using(
    cli: &Cli,
    env: &EnvSnapshot,
    state_dir: &Path,
    read: impl FnMut(&Path) -> std::io::Result<String>,
) -> Result<(AppConfig, AcpConfig), ConfigError> {
    let path = config_path(state_dir);
    let config_dir = path.parent();
    let doc = read_startup_document(&path, read)?;
    let app = load_with_source(cli, env, &doc, config_dir).map_err(LoadError::into_error)?;
    let acp = load_acp_document(&doc, state_dir, config_dir)?;
    Ok((app, acp))
}

fn read_startup_document(
    path: &Path,
    read: impl FnOnce(&Path) -> std::io::Result<String>,
) -> Result<ConfigDocument, ConfigError> {
    match read(path) {
        Ok(text) => ConfigDocument::parse_with_path(Some(&text), Some(path)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ConfigDocument::parse(None),
        Err(_) => Err(ConfigError::StartupFailed(
            "configuration file is unavailable. Check the file path and read permissions.".into(),
        )
        .with_origin(ConfigValueOrigin::File(ConfigLocation {
            path: path.to_path_buf(),
            line: 1,
            column: 1,
        }))),
    }
}

/// Load application settings with origins tied to an explicit configuration file.
pub fn load_config_from_path(
    cli: &Cli,
    env: &EnvSnapshot,
    path: &Path,
) -> Result<AppConfig, ConfigError> {
    let text = std::fs::read_to_string(path).map_err(|err| {
        ConfigError::StartupFailed(format!(
            "{}. Check the configuration file path and read permissions.",
            sanitize_config_diagnostic(&err.to_string())
        ))
        .with_origin(ConfigValueOrigin::File(ConfigLocation {
            path: path.to_path_buf(),
            line: 1,
            column: 1,
        }))
    })?;
    let doc = ConfigDocument::parse_with_path(Some(&text), Some(path))?;
    load_with_source(cli, env, &doc, path.parent()).map_err(LoadError::into_error)
}

fn load_with_source(
    cli: &Cli,
    env: &EnvSnapshot,
    doc: &ConfigDocument,
    config_dir: Option<&Path>,
) -> Result<AppConfig, LoadError> {
    let policy = if cli.acp {
        CredentialPolicy::AllowMissingCredentials
    } else {
        CredentialPolicy::RequireCredentials
    };
    let mut cfg = load_app_for_display(cli, env, doc, config_dir, policy)?;
    if let Some(path) = doc.source_path() {
        let sources = ConfigSources::new(doc);
        cfg.subagent_origins = shell::SubagentOrigins {
            providers: sources.provider_origins(Some(path), &cfg.catalog, env, cli),
            mcp: cfg
                .mcp_servers
                .keys()
                .filter_map(|name| {
                    sources
                        .mcp_origin(path, name)
                        .map(|origin| (name.clone(), origin))
                })
                .collect(),
        };
    }
    Ok(cfg)
}

/// Priority: CLI flags > `TANDRIO_*` env > toml > built-in defaults.
pub fn load_config(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
) -> Result<AppConfig, ConfigError> {
    load_config_with_dir(cli, env, file, None)
}

/// Same as [`load_config`], resolving relative MCP `cwd` against `config_dir`.
pub fn load_config_with_dir(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
    config_dir: Option<&Path>,
) -> Result<AppConfig, ConfigError> {
    load_config_with_dir_with_policy(
        cli,
        env,
        file,
        config_dir,
        CredentialPolicy::RequireCredentials,
    )
}

pub(crate) fn load_config_with_dir_with_policy(
    cli: &Cli,
    env: &EnvSnapshot,
    file: Option<&str>,
    config_dir: Option<&Path>,
    policy: CredentialPolicy,
) -> Result<AppConfig, ConfigError> {
    let doc = ConfigDocument::parse(file)?;
    load_app_document(cli, env, &doc, config_dir, policy).map_err(ConfigError::into_legacy_root)
}

/// Load application settings from an existing configuration snapshot.
pub(crate) fn load_app_document(
    cli: &Cli,
    env: &EnvSnapshot,
    doc: &ConfigDocument,
    config_dir: Option<&Path>,
    policy: CredentialPolicy,
) -> Result<AppConfig, ConfigError> {
    load_app_for_display(cli, env, doc, config_dir, policy).map_err(LoadError::into_error)
}

pub(crate) fn load_app_for_display(
    cli: &Cli,
    env: &EnvSnapshot,
    doc: &ConfigDocument,
    config_dir: Option<&Path>,
    policy: CredentialPolicy,
) -> Result<AppConfig, LoadError> {
    let file = parse_file(doc)?;
    let source = doc.source();
    let has_providers = source.get("providers").is_some();
    let configured_ids = configured_provider_ids(source);
    let file_synthesizes_default = !has_providers || has_connection_key(source);
    let endpoint_override_requested = nonempty(cli.api.as_deref()).is_some()
        || nonempty(cli.base_url.as_deref()).is_some()
        || nonempty(env.base_url.as_deref()).is_some();
    let mut route_names = Vec::new();
    if !has_providers || file_synthesizes_default || endpoint_override_requested {
        route_names.push("default".to_string());
    }
    route_names.extend(configured_ids.iter().cloned());
    let implicit_model_id = synthesis_model_id(cli, env, &file, &route_names);

    let mut build = load_provider_catalog_with_key_and_failures(
        doc,
        &implicit_model_id,
        env.api_key.as_deref(),
        policy,
    )?;
    let applied = apply_process_endpoint_with_doc(
        doc,
        &mut build,
        &file,
        cli,
        env,
        &implicit_model_id,
        policy,
    )?;
    let mut catalog = build.catalog;
    let failures = build.failures;
    if catalog.providers.is_empty() {
        let error = catalog_empty_error_with_origin(doc, &catalog.warnings, &failures);
        return Err(diagnostic::catalog_error(doc, cli, env, &failures, error));
    }

    // Preserve an explicitly selected invalid model's error. Otherwise the
    // implicit provider would re-synthesize the same id after catalog pruning.
    let selection = |catalog: &ProviderCatalog| {
        resolve_startup(
            doc,
            catalog,
            cli,
            env,
            &file,
            &configured_ids,
            &implicit_model_id,
        )
    };
    let original = selection(&catalog)
        .ok()
        .map(|s| (s.route_name, s.model.id, s.model.prompt_cache_overrides));
    let mut rejected = resolve_catalog_cache_detailed(&mut catalog);
    if let Some((route_name, model_id, overrides)) = original {
        if let Some((kind, error)) = rejected.remove(&(route_name.clone(), model_id.clone())) {
            return Err(attach_prompt_cache_origin(
                doc,
                cli,
                env,
                PromptCacheErrorRoute {
                    route_name: &route_name,
                    model_id: &model_id,
                    breakpoints_auto: overrides.supports_prompt_cache_breakpoints.is_none(),
                },
                kind,
                error,
            )
            .into());
        }
    }
    if catalog.providers.is_empty() {
        let error = catalog_empty_error_with_origin(doc, &catalog.warnings, &failures);
        return Err(diagnostic::catalog_error(doc, cli, env, &failures, error));
    }
    let mut selection = selection(&catalog).map_err(|err| {
        if matches!(err.root(), ConfigError::UnknownModel(_)) {
            diagnostic::catalog_error(doc, cli, env, &failures, err)
        } else {
            err.into()
        }
    })?;
    let provider = catalog
        .providers
        .iter()
        .find(|p| p.route_name == selection.route_name)
        .ok_or_else(|| {
            ConfigError::UnknownModel(selection.route_name.clone())
                .with_optional_origin(doc.file_origin(&["provider"]))
        })?;
    if !provider
        .models
        .iter()
        .any(|model| model.id == selection.model.id)
    {
        // An unlisted startup model on the implicit provider inherits its local
        // preferences. Every listed model was already resolved above.
        selection.model.prompt_cache_overrides = provider.prompt_cache_overrides.clone();
        let mut warnings = Vec::new();
        selection.model.prompt_cache = resolve_prompt_cache_detailed(
            catalog.prompt_cache_enabled,
            &selection.model.prompt_cache_overrides,
            provider.api,
            &provider.base_url,
            &selection.model.id,
            &mut warnings,
        )
        .map_err(|(kind, error)| {
            attach_prompt_cache_origin(
                doc,
                cli,
                env,
                PromptCacheErrorRoute {
                    route_name: &selection.route_name,
                    model_id: &selection.model.id,
                    breakpoints_auto: selection
                        .model
                        .prompt_cache_overrides
                        .supports_prompt_cache_breakpoints
                        .is_none(),
                },
                kind,
                error,
            )
        })?;
        catalog.warnings.extend(warnings.iter().map(|warning| {
            route_cache_diagnostic(
                &sampler::EndpointRedactor::from_endpoint_parts(
                    provider.api_key.as_deref(),
                    &provider.headers,
                    &provider.query_params,
                    &provider.base_url,
                    provider.api,
                    provider.models_url.as_deref(),
                ),
                &selection.route_name,
                &selection.model.id,
                warning,
            )
        }));
    }
    let windows = startup_windows(
        cli,
        env,
        &selection.model,
        selection.route_name == "default",
        &file,
    );
    let thinking_level = startup_thinking_level(&selection.model, catalog.default_thinking_level);
    let notice = if has_providers && applied && selection.route_name != "default" {
        Some(ENDPOINT_OVERRIDE_NOTICE)
    } else {
        None
    };
    let api = provider.api;
    let auth = provider.auth;
    let base_url = provider.base_url.clone();
    let api_key = provider.api_key.clone();
    let headers = merge_headers(&provider.headers, &selection.model.headers);
    let query_params = provider.query_params.clone();
    let model_discovery = provider.model_discovery;
    let models_url = provider.models_url.clone();
    let models_inherit_request_config = provider.models_inherit_request_config;
    let include_stream_options = provider.include_stream_options;
    let model = selection.model.id.clone();
    let route_name = selection.route_name.clone();
    let accepts_images = selection.model.accepts_images;
    let reasoning = selection.model.reasoning;
    let thinking_map = selection.model.thinking_map.clone();

    for warning in &env.warnings {
        push_warning_unique(&mut catalog.warnings, warning.clone());
    }
    for (key, _) in source.as_table().iter() {
        if !KNOWN_TOP_LEVEL_KEYS.contains(&key) {
            let shown = sanitize_small_model_warning_ident(key);
            push_warning_unique(
                &mut catalog.warnings,
                format!("config.toml: unknown top-level key '{shown}'"),
            );
        }
    }
    if env.context_window == Some(0) {
        push_warning_unique(
            &mut catalog.warnings,
            "ignoring invalid TANDRIO_CONTEXT_WINDOW: expected positive integer".to_string(),
        );
    }
    if env.max_completion_tokens == Some(0) {
        push_warning_unique(
            &mut catalog.warnings,
            "ignoring invalid TANDRIO_MAX_COMPLETION_TOKENS: expected positive integer".to_string(),
        );
    }
    if file.context_window == Some(0) {
        push_warning_unique(
            &mut catalog.warnings,
            "config.toml: context_window must be > 0; ignoring".to_string(),
        );
    }
    if file.max_completion_tokens == Some(0) {
        push_warning_unique(
            &mut catalog.warnings,
            "config.toml: max_completion_tokens must be > 0; ignoring".to_string(),
        );
    }
    if env
        .auto_compact_threshold_percent
        .is_some_and(|value| !(1..=100).contains(&value))
    {
        push_warning_unique(
            &mut catalog.warnings,
            "ignoring invalid TANDRIO_AUTO_COMPACT_THRESHOLD: expected integer in 1..=100"
                .to_string(),
        );
    }
    if let Some(value) = file.auto_compact_threshold_percent {
        if !(1..=100).contains(&value) {
            push_warning_unique(
                &mut catalog.warnings,
                format!(
                    "config.toml: auto_compact_threshold_percent ({value}) out of range 1..=100; ignoring"
                ),
            );
        }
    }
    let auto_compact_threshold_percent = cli
        .auto_compact_threshold_percent
        .filter(|value| (1..=100).contains(value))
        .or_else(|| {
            env.auto_compact_threshold_percent
                .filter(|value| (1..=100).contains(value))
        })
        .or_else(|| {
            file.auto_compact_threshold_percent
                .filter(|value| (1..=100).contains(value))
        })
        .unwrap_or(DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    let follow_up_behavior =
        parse_follow_up_behavior(file.follow_up_behavior.as_ref(), &mut catalog.warnings);
    let theme = parse_theme(file.theme.as_ref(), &mut catalog.warnings);
    let run_edit_cards = parse_run_edit_cards(file.run_edit_cards.as_ref(), &mut catalog.warnings);
    let show_timestamps =
        parse_show_timestamps(file.show_timestamps.as_ref(), &mut catalog.warnings);
    let (mcp_servers, mcp_diagnostics) = parse_mcp_servers(file.mcp_servers, config_dir);
    let role_source = source
        .get("subagents")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("roles"))
        .and_then(toml_edit::Item::as_table_like);
    let (max_resident_subagents, wait_bounds, role_catalog) =
        parse_subagents_config(doc, file.subagents, role_source)?;
    let tools = parse_tools_config(doc, file.tools)?;
    let small_model = resolve_small_model(file.small_model, &mut catalog);
    let (worktree, worktree_warnings) = parse_worktree_config(&file.worktree);
    for warning in worktree_warnings {
        push_warning_unique(&mut catalog.warnings, warning);
    }
    let subagent_origins = ephemeral_origins(&catalog, &mcp_servers);
    let permission_rules_origin = if file.permission.rules.is_empty() {
        None
    } else {
        doc.first_file_origin(&[&["permission", "rules"], &["permission"]])
    };
    let writable_roots_origin = if file.workspace.writable_roots.is_empty() {
        None
    } else {
        doc.first_file_origin(&[&["workspace", "writable_roots"], &["workspace"]])
    };

    Ok(AppConfig {
        prompt_cache: selection.model.prompt_cache,
        prompt_cache_overrides: selection.model.prompt_cache_overrides,
        api,
        auth,
        base_url,
        api_key,
        model,
        headers,
        query_params,
        context_window: windows.context_window,
        context_window_overridden: windows.context_window_overridden,
        max_completion_tokens: windows.max_completion_tokens,
        max_completion_tokens_overridden: windows.max_completion_tokens_overridden,
        parallel_tool_calls: selection.model.parallel_tool_calls,
        auto_compact_threshold_percent,
        model_discovery,
        models_url,
        models_inherit_request_config,
        include_stream_options,
        permission_rules: file.permission.rules,
        disable_default_deny: file.permission.disable_default_deny,
        writable_roots: file.workspace.writable_roots,
        enforce_workspace_boundary: file.workspace.enforce_boundary,
        bash_requires_sandbox: file.workspace.bash_requires_sandbox,
        mcp_servers,
        mcp_diagnostics,
        skills: file.skills,
        follow_up_behavior,
        theme,
        run_edit_cards,
        show_timestamps,
        catalog,
        route_name,
        accepts_images,
        reasoning,
        thinking_level,
        thinking_map,
        endpoint_override_notice: notice,
        background_task_auto_wake: file.background_task_auto_wake,
        task_log_limit_mib: file.task_log_limit_mib,
        task_log_session_limit_mib: file.task_log_session_limit_mib,
        max_resident_subagents,
        wait_bounds,
        role_catalog,
        tools,
        small_model,
        worktree,
        subagent_origins,
        permission_rules_origin,
        writable_roots_origin,
    })
}

fn cache_field_origin(
    doc: &ConfigDocument,
    route_name: &str,
    source_index: Option<usize>,
    model_id: &str,
    field: &str,
) -> Option<ConfigValueOrigin> {
    if route_name == "default" {
        return doc.first_file_origin(&[&["models", model_id, field], &[field]]);
    }
    let mut keys: Vec<String> = Vec::new();
    if let Some(idx) = source_index {
        keys.push(idx.to_string());
    }
    if !route_name.is_empty() && !keys.iter().any(|k| k == route_name) {
        keys.push(route_name.to_string());
    }
    for key in &keys {
        if let Some(origin) =
            doc.file_origin(&["providers", key.as_str(), "models", model_id, field])
        {
            return Some(origin);
        }
    }
    for key in &keys {
        if let Some(origin) = doc.file_origin(&["providers", key.as_str(), field]) {
            return Some(origin);
        }
    }
    None
}

struct PromptCacheErrorRoute<'a> {
    route_name: &'a str,
    model_id: &'a str,
    breakpoints_auto: bool,
}

fn attach_prompt_cache_origin(
    doc: &ConfigDocument,
    cli: &Cli,
    env: &EnvSnapshot,
    route: PromptCacheErrorRoute<'_>,
    kind: PromptCacheFailureKind,
    error: ConfigError,
) -> ConfigError {
    let PromptCacheErrorRoute {
        route_name,
        model_id,
        breakpoints_auto,
    } = route;
    let source_index = doc
        .catalog_projection()
        .ok()
        .and_then(|proj| proj.file.provider_source_index(route_name));
    let base_url_origin = if route_name == "default" {
        if nonempty(cli.base_url.as_deref()).is_some() {
            Some(ConfigValueOrigin::Cli("--base-url"))
        } else if nonempty(env.base_url.as_deref()).is_some() {
            Some(ConfigValueOrigin::Env("TANDRIO_BASE_URL"))
        } else {
            doc.file_origin(&["base_url"])
        }
    } else {
        provider_location_origin(doc, route_name, source_index, &["base_url"])
    };
    let api_origin = if route_name == "default" {
        if nonempty(cli.api.as_deref()).is_some() {
            Some(ConfigValueOrigin::Cli("--api"))
        } else {
            doc.file_origin(&["api"])
        }
    } else {
        provider_location_origin(doc, route_name, source_index, &["api"])
    };
    let model_origin = if nonempty(cli.model.as_deref()).is_some() {
        Some(ConfigValueOrigin::Cli("--model"))
    } else if nonempty(env.model.as_deref()).is_some() {
        Some(ConfigValueOrigin::Env("TANDRIO_MODEL"))
    } else if route_name == "default" {
        doc.first_file_origin(&[&["model"], &["models", model_id]])
    } else {
        doc.file_origin(&["model"]).or_else(|| {
            provider_location_origin(doc, route_name, source_index, &["models", model_id])
        })
    };

    let origin = match kind {
        PromptCacheFailureKind::InvalidEndpoint => base_url_origin,
        PromptCacheFailureKind::BadSessionHeader => cache_field_origin(
            doc,
            route_name,
            source_index,
            model_id,
            "prompt_cache_session_header",
        ),
        PromptCacheFailureKind::UnsupportedMode => {
            let mode_origin =
                cache_field_origin(doc, route_name, source_index, model_id, "prompt_cache_mode");
            let bp_origin = cache_field_origin(
                doc,
                route_name,
                source_index,
                model_id,
                "supports_prompt_cache_breakpoints",
            );
            merge_origins([
                mode_origin,
                bp_origin,
                breakpoints_auto.then_some(base_url_origin).flatten(),
                breakpoints_auto.then_some(model_origin).flatten(),
            ])
        }
        PromptCacheFailureKind::UnsupportedTtl => {
            let ttl_origin =
                cache_field_origin(doc, route_name, source_index, model_id, "prompt_cache_ttl");
            let bp_origin = cache_field_origin(
                doc,
                route_name,
                source_index,
                model_id,
                "supports_prompt_cache_breakpoints",
            );
            merge_origins([
                ttl_origin,
                api_origin,
                base_url_origin,
                bp_origin,
                breakpoints_auto.then_some(model_origin).flatten(),
            ])
        }
    };
    error.with_optional_origin(origin)
}

#[cfg(test)]
mod test_support {
    use clap::Parser;

    use super::EnvSnapshot;

    pub(super) fn settings_cli() -> crate::cli::Cli {
        crate::cli::Cli::try_parse_from(["tandrio"]).unwrap()
    }

    pub(super) fn settings_env() -> EnvSnapshot {
        EnvSnapshot {
            api_key: Some("test-key".into()),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acp_startup_reads_config_once() {
        use clap::Parser;

        let state_dir = tempfile::tempdir().unwrap();
        let path = config_path(state_dir.path());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"
                auth = "none"
                model = "first"

                [acp.limits]
                frame_bytes = 201326592
            "#,
        )
        .unwrap();
        let cli = Cli::parse_from(["tandrio", "--acp"]);
        let mut reads = 0;
        let (app, acp) = load_startup_config_with_acp_using(
            &cli,
            &EnvSnapshot::default(),
            state_dir.path(),
            |path| {
                reads += 1;
                let text = std::fs::read_to_string(path)?;
                std::fs::write(
                    path,
                    r#"
                        auth = "none"
                        model = "second"

                        [acp.limits]
                        frame_bytes = 268435456
                    "#,
                )?;
                Ok(text)
            },
        )
        .unwrap();

        assert_eq!(reads, 1);
        assert_eq!(app.model, "first");
        assert_eq!(acp.limits.frame_bytes, 201_326_592);
    }

    #[test]
    fn startup_acp_loader_handles_missing_corrupt_and_unreadable_files() {
        use clap::Parser;

        let state_dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from(["tandrio", "--acp"]);

        // Missing file succeeds as empty config and creates nothing.
        let (app, _acp) = load_startup_config_with_acp_using(
            &cli,
            &EnvSnapshot::default(),
            state_dir.path(),
            |_| Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
        )
        .expect("missing config should succeed");
        assert!(app.api_key.is_none());

        // Corrupt file returns InvalidData with path + span + sanitized message.
        let cfg_path = config_path(state_dir.path());
        let err = load_startup_config_with_acp_using(
            &cli,
            &EnvSnapshot::default(),
            state_dir.path(),
            |_| Ok("model = \"gpt-5\"\napi_key = \"sk-secret-sentinel-987654\n".into()),
        )
        .unwrap_err();
        assert!(err.is_invalid_toml());
        assert_eq!(err.io_error_kind(), std::io::ErrorKind::InvalidData);
        let Some(ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected File origin, got {err:?}");
        };
        assert_eq!(loc.path, cfg_path);
        assert_eq!(loc.line, 2);
        assert!(!err.to_string().contains("sk-secret-sentinel-987654"));

        // PermissionDenied must fail rather than falling back to empty config.
        let io_err = load_startup_config_with_acp_using(
            &cli,
            &EnvSnapshot::default(),
            state_dir.path(),
            |_| Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        )
        .unwrap_err();
        assert!(matches!(io_err.root(), ConfigError::StartupFailed(_)));
        assert_eq!(
            io_err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path: cfg_path,
                line: 1,
                column: 1,
            }))
        );
    }

    #[test]
    fn post_merge_validation_locates_toml_field_env_cli_and_combined_origins() {
        use clap::Parser;

        // 1. Invalid `base_url` in TOML line 4 -> `{path}:4:{col}:` and redacts URL credentials.
        let home1 = tempfile::tempdir().unwrap();
        let path1 = config_path(home1.path());
        std::fs::create_dir_all(path1.parent().unwrap()).unwrap();
        std::fs::write(
            &path1,
            concat!(
                "# line 1\n",
                "api_key = \"sk-valid-test\"\n",
                "model = \"gpt-5\"\n",
                "base_url = \"ftp://alice:url-secret-sentinel-111@bad.example/v1\"\n",
            ),
        )
        .unwrap();
        let err1 = load_startup_config(
            &Cli::parse_from(["tandrio"]),
            &EnvSnapshot::default(),
            Some(home1.path()),
        )
        .unwrap_err();
        assert!(
            matches!(err1.root(), ConfigError::BadBaseUrl(_)),
            "{err1:?}"
        );
        let Some(ConfigValueOrigin::File(loc1)) = err1.origin() else {
            panic!("expected File origin for TOML base_url, got {err1:?}");
        };
        assert_eq!(loc1.path, path1);
        assert_eq!(loc1.line, 4);
        assert_eq!(loc1.column, 1);
        let diag1 = err1.startup_diagnostic().format_single_line();
        assert!(
            diag1.starts_with(&format!("{}:4:{}: ", path1.display(), loc1.column)),
            "{diag1}"
        );
        assert!(!diag1.contains("url-secret-sentinel-111"), "{diag1}");
        assert!(
            !err1.to_string().contains("url-secret-sentinel-111"),
            "{err1}"
        );

        // 2. Invalid `base_url` via `TANDRIO_BASE_URL` -> `env TANDRIO_BASE_URL` (not file line).
        let home2 = tempfile::tempdir().unwrap();
        let path2 = config_path(home2.path());
        std::fs::create_dir_all(path2.parent().unwrap()).unwrap();
        std::fs::write(
            &path2,
            "api_key = \"sk-valid-test\"\nbase_url = \"https://valid.example/v1\"\n",
        )
        .unwrap();
        let env2 = EnvSnapshot {
            base_url: Some("ftp://bob:env-url-sentinel-222@bad-env.example/v1".into()),
            ..Default::default()
        };
        let err2 = load_startup_config(&Cli::parse_from(["tandrio"]), &env2, Some(home2.path()))
            .unwrap_err();
        assert!(
            matches!(err2.root(), ConfigError::BadBaseUrl(_)),
            "{err2:?}"
        );
        assert_eq!(
            err2.origin(),
            Some(&ConfigValueOrigin::Env("TANDRIO_BASE_URL"))
        );
        let diag2 = err2.startup_diagnostic().format_single_line();
        assert!(diag2.starts_with("env TANDRIO_BASE_URL: "), "{diag2}");
        assert!(!diag2.contains(&path2.display().to_string()), "{diag2}");
        assert!(!diag2.contains("env-url-sentinel-222"), "{diag2}");

        // 3. Invalid `api` via `--api bogus` -> `cli --api`.
        let err3 = load_startup_config(
            &Cli::parse_from(["tandrio", "--api", "bogus"]),
            &EnvSnapshot {
                api_key: Some("k".into()),
                ..Default::default()
            },
            Some(home2.path()),
        )
        .unwrap_err();
        assert!(
            matches!(err3.root(), ConfigError::BadApi(raw) if raw == "bogus"),
            "{err3:?}"
        );
        assert_eq!(err3.origin(), Some(&ConfigValueOrigin::Cli("--api")));
        let diag3 = err3.startup_diagnostic().format_single_line();
        assert!(diag3.starts_with("cli --api: "), "{diag3}");
        assert!(
            diag3.contains("Set api to chat_completions, responses or messages"),
            "{diag3}"
        );
        assert!(!diag3.contains("bogus"), "{diag3}");

        // 4. Valid TOML `providers` + `--model nonexistent/foo` -> Merged([Cli("--model"), File(providers)]).
        let home4 = tempfile::tempdir().unwrap();
        let path4 = config_path(home4.path());
        std::fs::create_dir_all(path4.parent().unwrap()).unwrap();
        std::fs::write(
            &path4,
            concat!(
                "# line 1\n",
                "# line 2\n",
                "[[providers]]\n",
                "id = \"openai\"\n",
                "base_url = \"https://openai.example/v1\"\n",
                "api_key = \"k\"\n",
                "\n",
                "[[providers.models]]\n",
                "id = \"gpt-5\"\n",
            ),
        )
        .unwrap();
        let err4 = load_startup_config(
            &Cli::parse_from(["tandrio", "--model", "nonexistent/foo"]),
            &EnvSnapshot::default(),
            Some(home4.path()),
        )
        .unwrap_err();
        assert!(
            matches!(err4.root(), ConfigError::UnknownModel(_)),
            "{err4:?}"
        );
        let Some(ConfigValueOrigin::Merged(origins4)) = err4.origin() else {
            panic!("expected Merged origin for --model + providers, got {err4:?}");
        };
        assert!(
            origins4.contains(&ConfigValueOrigin::Cli("--model")),
            "{origins4:?}"
        );
        let providers_loc = origins4
            .iter()
            .find_map(|o| match o {
                ConfigValueOrigin::File(loc) => Some(loc),
                _ => None,
            })
            .expect("expected File origin for providers");
        assert_eq!(providers_loc.path, path4);
        assert_eq!(providers_loc.line, 3);
        let diag4 = err4.startup_diagnostic().format_single_line();
        assert!(diag4.contains("cli --model"), "{diag4}");
        assert!(
            diag4.contains(&format!("{}:3:{}", path4.display(), providers_loc.column)),
            "{diag4}"
        );

        // 5. Invalid `[acp]` field in ACP startup -> exact `{path}:{line}:{col}` in ACP config file.
        let state5 = tempfile::tempdir().unwrap();
        let path5 = config_path(state5.path());
        std::fs::create_dir_all(path5.parent().unwrap()).unwrap();
        std::fs::write(
            &path5,
            concat!(
                "auth = \"none\"\n",
                "\n",
                "[acp.limits]\n",
                "frame_bytes = 0\n",
            ),
        )
        .unwrap();
        let err5 = load_startup_config_with_acp(
            &Cli::parse_from(["tandrio", "--acp"]),
            &EnvSnapshot::default(),
            state5.path(),
        )
        .unwrap_err();
        assert!(matches!(err5.root(), ConfigError::BadAcp(_)), "{err5:?}");
        let Some(ConfigValueOrigin::File(loc5)) = err5.origin() else {
            panic!("expected File origin for invalid [acp] limit, got {err5:?}");
        };
        assert_eq!(loc5.path, path5);
        assert_eq!(loc5.line, 4);
        assert_eq!(loc5.column, 1);
        let diag5 = err5.startup_diagnostic().format_single_line();
        assert!(
            diag5.starts_with(&format!("{}:4:1: ", path5.display())),
            "{diag5}"
        );

        // 6. Error values containing credential sentinels (bad header, URL user:pass, BadAcp) are redacted.
        let home6 = tempfile::tempdir().unwrap();
        let path6 = config_path(home6.path());
        std::fs::create_dir_all(path6.parent().unwrap()).unwrap();
        std::fs::write(
            &path6,
            concat!(
                "api_key = \"k\"\n",
                "[headers]\n",
                "\"bad name sk-hdr-sentinel-666\" = \"Bearer sk-hdr-val-777\"\n",
            ),
        )
        .unwrap();
        let err6 = load_startup_config(
            &Cli::parse_from(["tandrio"]),
            &EnvSnapshot::default(),
            Some(home6.path()),
        )
        .unwrap_err();
        assert!(matches!(err6.root(), ConfigError::BadHeader(_)), "{err6:?}");
        let Some(ConfigValueOrigin::File(loc6)) = err6.origin() else {
            panic!("expected File origin for BadHeader, got {err6:?}");
        };
        assert_eq!(loc6.path, path6);
        assert_eq!(loc6.line, 3);
        let diag6 = err6.startup_diagnostic().format_single_line();
        assert!(
            diag6.starts_with(&format!("{}:3:", path6.display())),
            "{diag6}"
        );
        assert!(!diag6.contains("sk-hdr-sentinel-666"), "{diag6}");
        assert!(!diag6.contains("sk-hdr-val-777"), "{diag6}");
        assert!(!err6.to_string().contains("sk-hdr-sentinel-666"), "{err6}");

        for (err, sentinel) in [
            (
                ConfigError::BadBaseUrl("ftp://user:base-pass-sentinel@bad.example/v1".into()),
                "base-pass-sentinel",
            ),
            (
                ConfigError::BadModelsUrl(
                    "ftp://user:models-pass-sentinel@bad.example/models".into(),
                ),
                "models-pass-sentinel",
            ),
            (
                ConfigError::BadHeader("Bearer sk-raw-header-sentinel".into()),
                "sk-raw-header-sentinel",
            ),
            (
                ConfigError::BadAcp("endpoint https://user:acp-pass-sentinel@bad.example".into()),
                "acp-pass-sentinel",
            ),
        ] {
            assert!(!err.to_string().contains(sentinel), "{err}");
            let diag = err.startup_diagnostic().format_single_line();
            assert!(!diag.contains(sentinel), "{diag}");
        }
    }

    #[test]
    fn post_merge_validation_covers_all_table_origins_and_merged_cases() {
        use clap::Parser;

        let load_text = |text: &str, cli: &Cli, env: &EnvSnapshot| {
            let home = tempfile::tempdir().unwrap();
            let path = config_path(home.path());
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, text).unwrap();
            let res = load_startup_config(cli, env, Some(home.path()));
            (home, path, res)
        };
        let empty = Cli::parse_from(["tandrio"]);

        // Named provider BadBaseUrl, BadModelsUrl, BadApi, BadAuth, BadHeader, MissingApiKey
        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"relay\"\napi = \"bogus\"\nbase_url = \"https://relay.example/v1\"\napi_key = \"k\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(matches!(err.root(), ConfigError::BadApi(_)), "{err:?}");
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"relay\"\nauth = \"magic\"\nbase_url = \"https://relay.example/v1\"\napi_key = \"k\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(matches!(err.root(), ConfigError::BadAuth), "{err:?}");
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"relay\"\nbase_url = \"https://relay.example/v1\"\nmodels_url = \"ftp://user:sec@bad.example/models\"\napi_key = \"k\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::BadModelsUrl(_)),
            "{err:?}"
        );
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 4,
                column: 1
            }))
        );
        assert!(!err
            .startup_diagnostic()
            .format_single_line()
            .contains("sec"));

        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"relay\"\nbase_url = \"https://relay.example/v1\"\napi_key = \"k\"\n[providers.headers]\n\"bad hdr\" = \"1\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(matches!(err.root(), ConfigError::BadHeader(_)), "{err:?}");
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 6,
                column: 1
            }))
        );

        // MissingApiKey: top-level explicit auth without TANDRIO_API_KEY -> Merged([File(auth), Env(TANDRIO_API_KEY)])
        let (_h, path, err) = load_text(
            "model = \"gpt-5\"\nauth = \"api_key\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(matches!(err.root(), ConfigError::MissingApiKey), "{err:?}");
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::Merged(vec![
                ConfigValueOrigin::File(ConfigLocation {
                    path,
                    line: 2,
                    column: 1
                }),
                ConfigValueOrigin::Env("TANDRIO_API_KEY"),
            ]))
        );

        // MissingApiKey: named provider without key -> File(provider)
        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"relay\"\nbase_url = \"https://relay.example/v1\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(matches!(err.root(), ConfigError::MissingApiKey), "{err:?}");
        let Some(ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected File origin, got {err:?}");
        };
        assert_eq!(loc.path, path);
        assert_eq!(loc.line, 1);

        // Env TANDRIO_MODEL mismatch + [[providers]] -> Merged([Env(TANDRIO_MODEL), File(providers)])
        let (_h, path, err) = load_text(
            "# c\n[[providers]]\nid = \"relay\"\nbase_url = \"https://relay.example/v1\"\napi_key = \"k\"\n[[providers.models]]\nid = \"m\"\n",
            &empty,
            &EnvSnapshot {
                model: Some("relay/missing".into()),
                ..Default::default()
            },
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::UnknownModel(_)),
            "{err:?}"
        );
        let Some(ConfigValueOrigin::Merged(origins)) = err.origin() else {
            panic!("expected Merged origin, got {err:?}");
        };
        assert!(origins.contains(&ConfigValueOrigin::Env("TANDRIO_MODEL")));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == path && l.line == 2)));

        // AmbiguousModel via CLI --model + [[providers]] -> Merged
        let (_h, path, err) = load_text(
            "[[providers]]\nid = \"a\"\nbase_url = \"https://a.example/v1\"\napi_key = \"k\"\n[[providers.models]]\nid = \"shared\"\n[[providers]]\nid = \"b\"\nbase_url = \"https://b.example/v1\"\napi_key = \"k\"\n[[providers.models]]\nid = \"shared\"\n",
            &Cli::parse_from(["tandrio", "--model", "shared"]),
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::AmbiguousModel { .. }),
            "{err:?}"
        );
        let Some(ConfigValueOrigin::Merged(origins)) = err.origin() else {
            panic!("expected Merged origin, got {err:?}");
        };
        assert!(origins.contains(&ConfigValueOrigin::Cli("--model")));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == path && l.line == 1)));

        // BadSubagentConfig & BadToolsConfig locate exact lines
        let (_h, path, err) = load_text(
            "api_key = \"k\"\n[subagents]\nwait_min_ms = 0\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::BadSubagentConfig(_)),
            "{err:?}"
        );
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        let (_h, path, err) = load_text(
            "api_key = \"k\"\n[tools]\nmode = \"bogus\"\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::BadToolsConfig(_)),
            "{err:?}"
        );
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        // BadPermissionRule & BadWritableRoot preserve file origin via AppConfig
        let (_h, path, cfg) = load_text(
            "api_key = \"k\"\n[permission]\nrules = [{ action = \"deny\", tool = \"read\", pattern = \"[\" }]\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let cfg = cfg.unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let err = session_policy_from_app_config(&cfg, cwd.path()).unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::BadPermissionRule(_)),
            "{err:?}"
        );
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        let blocker = cwd.path().join("regular_file");
        std::fs::write(&blocker, "x").unwrap();
        let (_h, path, cfg) = load_text(
            "api_key = \"k\"\n[workspace]\nwritable_roots = [\"regular_file/child\"]\n",
            &empty,
            &EnvSnapshot::default(),
        );
        let cfg = cfg.unwrap();
        let err = session_policy_from_app_config(&cfg, cwd.path()).unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::BadWritableRoot(_)),
            "{err:?}"
        );
        assert_eq!(
            err.origin(),
            Some(&ConfigValueOrigin::File(ConfigLocation {
                path,
                line: 3,
                column: 1
            }))
        );

        // Merged prompt_cache_ttl + base_url + --api chat_completions -> Merged([File(...), Cli("--api"), ...])
        let (_h, path, err) = load_text(
            "api_key = \"k\"\nbase_url = \"https://east.openai.azure.com/v1\"\nmodel = \"gpt-5.6\"\nprompt_cache_ttl = \"12h\"\n",
            &Cli::parse_from(["tandrio", "--api", "chat_completions"]),
            &EnvSnapshot::default(),
        );
        let err = err.unwrap_err();
        assert!(
            matches!(err.root(), ConfigError::StartupFailed(_)),
            "{err:?}"
        );
        let Some(ConfigValueOrigin::Merged(origins)) = err.origin() else {
            panic!("expected Merged origin, got {err:?}");
        };
        assert!(origins.contains(&ConfigValueOrigin::Cli("--api")));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == path && l.line == 2)));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == path && l.line == 3)));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == path && l.line == 4)));

        // Uppercase `SK-...` short token redaction matches lowercase `sk-` handling.
        assert_eq!(
            sanitize_config_diagnostic("unexpected token SK-UpperCase987 in header"),
            "unexpected token <redacted> in header"
        );

        // ACP active_profile mismatch + decode error + single read check
        let state = tempfile::tempdir().unwrap();
        let acp_path = config_path(state.path());
        std::fs::create_dir_all(acp_path.parent().unwrap()).unwrap();
        std::fs::write(
            &acp_path,
            "auth = \"none\"\n[acp]\nactive_profile = \"missing\"\n[[acp.workspace_profiles]]\nname = \"local\"\nnamespace = \"native\"\n",
        )
        .unwrap();
        let mut reads = 0usize;
        let err = load_startup_config_with_acp_using(
            &Cli::parse_from(["tandrio", "--acp"]),
            &EnvSnapshot::default(),
            state.path(),
            |p| {
                reads += 1;
                std::fs::read_to_string(p)
            },
        )
        .unwrap_err();
        assert_eq!(reads, 1);
        assert!(matches!(err.root(), ConfigError::BadAcp(_)), "{err:?}");
        let Some(ConfigValueOrigin::Merged(origins)) = err.origin() else {
            panic!("expected Merged origin for ACP active_profile, got {err:?}");
        };
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == acp_path && l.line == 3)));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == acp_path && l.line == 4)));

        // ACP decode error (unknown field) locates exact line in config file
        std::fs::write(
            &acp_path,
            "auth = \"none\"\n[acp]\nunknown_acp_field = true\n",
        )
        .unwrap();
        let err = load_startup_config_with_acp(
            &Cli::parse_from(["tandrio", "--acp"]),
            &EnvSnapshot::default(),
            state.path(),
        )
        .unwrap_err();
        assert!(matches!(err.root(), ConfigError::BadAcp(_)), "{err:?}");
        let Some(ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected File origin for ACP decode error, got {err:?}");
        };
        assert_eq!(loc.path, acp_path);
        assert_eq!(loc.line, 3);

        // ACP remote writable_roots outside trusted_roots merges both field origins.
        std::fs::write(
            &acp_path,
            concat!(
                "auth = \"none\"\n",
                "[[acp.workspace_profiles]]\n",
                "name = \"remote\"\n",
                "namespace = \"remote-ns\"\n",
                "trusted_roots = [\"/srv/trusted\"]\n",
                "writable_roots = [\"/srv/other\"]\n",
                "service = \"/usr/bin/true\"\n",
            ),
        )
        .unwrap();
        let err = load_startup_config_with_acp(
            &Cli::parse_from(["tandrio", "--acp"]),
            &EnvSnapshot::default(),
            state.path(),
        )
        .unwrap_err();
        assert!(matches!(err.root(), ConfigError::BadAcp(_)), "{err:?}");
        let Some(ConfigValueOrigin::Merged(origins)) = err.origin() else {
            panic!(
                "expected Merged origin for ACP remote writable outside trusted roots, got {err:?}"
            );
        };
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == acp_path && l.line == 5)));
        assert!(origins
            .iter()
            .any(|o| matches!(o, ConfigValueOrigin::File(l) if l.path == acp_path && l.line == 6)));
    }
}
