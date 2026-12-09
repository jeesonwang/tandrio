use std::path::{Path, PathBuf};

use sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT;

use crate::cli::Cli;

mod acp;
mod document;
mod env;
mod mcp_servers;
mod models;
mod policy;
mod prompt_cache;
mod providers;
mod schema;
mod small_model;
mod subagents;
mod write;

pub use acp::{load_acp_config, AcpConfig, HelperBinding, WorkspaceProfileConfig};
pub use env::{EnvSnapshot, ProcessEndpointInputs};
pub use models::{
    load_model_catalog, resolve_model_token, ModelCapabilities, ModelCatalogEntry,
    ModelCatalogLoad, ModelTokenError, ResolvedModel,
};
pub use policy::session_policy_from_app_config;
pub use providers::{
    load_process_catalog, load_provider_catalog, ProviderCatalog, ProviderDefinition,
};
pub use schema::{
    print_config_error, AppConfig, ConfigDiagnostic, ConfigError, FollowUpBehavior, RunEditCards,
    ShowTimestamps, ThemePreference,
};
pub use write::{
    read_optional_top_level_string, read_startup_model, write_config_atomic,
    write_follow_up_behavior, write_model_thinking_level, write_skills_disabled,
    write_startup_selection, write_top_level_string, write_top_level_u8, ConfigWriteError,
    SkillsDisabledError,
};

pub(crate) use acp::load_acp_document;
pub(crate) use document::ConfigDocument;
pub(crate) use mcp_servers::parse_one_mcp_server;
pub(crate) use models::{
    parse_provider_models, resolved_model_windows, ModelFileEntry, DEFAULT_MODEL,
};
pub(crate) use policy::{resolve_writable_roots, session_policy_for_workspace};
pub(crate) use prompt_cache::{
    resolve_catalog_cache, resolve_prompt_cache, route_cache_diagnostic,
};
pub(crate) use providers::{
    available_provider_count, cache_source, catalog_is_implicit_only, headers_from_map,
    load_process_catalog_document, merge_headers, CatalogFile, CredentialPolicy, ProviderFile,
    CONNECTION_KEYS, DEFAULT_BASE_URL,
};

use env::nonempty;
use mcp_servers::parse_mcp_servers;
use models::{resolve_startup, startup_thinking_level, startup_windows, synthesis_model_id};
use providers::{
    apply_process_endpoint, configured_provider_ids, empty_catalog_error, has_connection_key,
    load_provider_catalog_with_key,
};
use schema::{
    parse_file, parse_follow_up_behavior, parse_run_edit_cards, parse_show_timestamps, parse_theme,
    parse_tools_config,
};
use small_model::{resolve_small_model, sanitize_small_model_warning_ident};
use subagents::{ephemeral_origins, parse_subagents_config};

const ENDPOINT_OVERRIDE_NOTICE: &str = "endpoint override applies to provider default";

pub fn config_path(home: &Path) -> PathBuf {
    home.join(".tandrio").join("config.toml")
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
    load_app_document(cli, env, &doc, config_dir, policy)
}

/// Load application settings from an existing configuration snapshot.
pub(crate) fn load_app_document(
    cli: &Cli,
    env: &EnvSnapshot,
    doc: &ConfigDocument,
    config_dir: Option<&Path>,
    policy: CredentialPolicy,
) -> Result<AppConfig, ConfigError> {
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

    let mut catalog =
        load_provider_catalog_with_key(doc, &implicit_model_id, env.api_key.as_deref(), policy)?;
    let applied = apply_process_endpoint(
        &mut catalog,
        &file,
        cli,
        env,
        has_providers,
        &implicit_model_id,
        policy,
    )?;
    if catalog.providers.is_empty() {
        return Err(empty_catalog_error(&catalog.warnings));
    }

    // Preserve an explicitly selected invalid model's error. Otherwise the
    // implicit provider would re-synthesize the same id after catalog pruning.
    let selection = |catalog: &ProviderCatalog| {
        resolve_startup(
            catalog,
            cli,
            env,
            &file,
            &configured_ids,
            &implicit_model_id,
        )
    };
    let original = selection(&catalog).ok().map(|s| (s.route_name, s.model.id));
    let mut rejected = resolve_catalog_cache(&mut catalog);
    if let Some(error) = original.and_then(|key| rejected.remove(&key)) {
        return Err(error);
    }
    if catalog.providers.is_empty() {
        return Err(empty_catalog_error(&catalog.warnings));
    }
    let mut selection = selection(&catalog)?;
    let provider = catalog
        .providers
        .iter()
        .find(|p| p.route_name == selection.route_name)
        .ok_or_else(|| ConfigError::UnknownModel(selection.route_name.clone()))?;
    if !provider
        .models
        .iter()
        .any(|model| model.id == selection.model.id)
    {
        // An unlisted startup model on the implicit provider inherits its local
        // preferences. Every listed model was already resolved above.
        selection.model.prompt_cache_overrides = provider.prompt_cache_overrides.clone();
        let mut warnings = Vec::new();
        selection.model.prompt_cache = resolve_prompt_cache(
            catalog.prompt_cache_enabled,
            &selection.model.prompt_cache_overrides,
            provider.api,
            &provider.base_url,
            &selection.model.id,
            &mut warnings,
        )?;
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

    let auto_compact_threshold_percent = cli
        .auto_compact_threshold_percent
        .or(env.auto_compact_threshold_percent)
        .or(file.auto_compact_threshold_percent)
        .filter(|value| (1..=100).contains(value))
        .unwrap_or(DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT);
    let follow_up_behavior = parse_follow_up_behavior(file.follow_up_behavior.as_ref());
    let theme = parse_theme(file.theme.as_ref());
    let run_edit_cards = parse_run_edit_cards(file.run_edit_cards.as_ref());
    let show_timestamps = parse_show_timestamps(file.show_timestamps.as_ref());
    let (mcp_servers, mcp_diagnostics) = parse_mcp_servers(file.mcp_servers, config_dir);
    let role_source = source
        .get("subagents")
        .and_then(toml_edit::Item::as_table_like)
        .and_then(|table| table.get("roles"))
        .and_then(toml_edit::Item::as_table_like);
    let (max_resident_subagents, wait_bounds, role_catalog) =
        parse_subagents_config(file.subagents, role_source, source.raw())?;
    let tools = parse_tools_config(file.tools)?;
    let small_model = resolve_small_model(file.small_model, &mut catalog);
    let subagent_origins = ephemeral_origins(&catalog, &mcp_servers);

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
        subagent_origins,
    })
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
