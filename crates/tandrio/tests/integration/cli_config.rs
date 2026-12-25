use std::path::{Path, PathBuf};
use std::sync::Arc;

use agent::PromptProfile;
use chat::ChatStateHandle;
use clap::Parser;
use protocol::{ConversationItem, ConversationResponse, ProviderScope, ToolCall};
use sampler::{derive_provider_scope, scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    definition_fingerprint, AgentHost, ConfigSourceRef, CredentialRef, FollowUpRoute,
    PersistedAgentDefinition, PersistedChildConfig, PersistedRouteSettings, PersistedSessionPolicy,
    ReloadConfigError, SamplerConfig, SessionCommand, SessionWiring, TurnOutcome,
};
use tandrio::{
    config_path, handle_clear, launch_plan, load_config, load_model_catalog, load_startup_config,
    lookup_resume_path, resolve_resume_path, run, session_policy_from_app_config,
    session_wiring_from_app_config, write_config_atomic, write_skills_disabled, ApiBackend,
    AuthScheme, Cli, ConfigError, EnvSnapshot, FollowUpBehavior, ModelCatalogEntry, ResumeError,
    SkillsDisabledError,
};
use tokio::sync::oneshot;
use tokio::time::{timeout, Duration};
use tools::{AtomicPermission, PolicyVerdict, SessionPolicy, ToolAccess};

fn empty_cli() -> Cli {
    Cli::try_parse_from(["tandrio"]).unwrap()
}

fn key_env() -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
}

fn tempfile_home() -> PathBuf {
    tempfile::tempdir().unwrap().path().to_path_buf()
}

async fn run_with(cli: Cli, env: EnvSnapshot, home: PathBuf) -> i32 {
    run(cli, env, Some(home)).await
}

#[test]
fn cli_parses_print_bypass_resume_api() {
    let c = Cli::try_parse_from([
        "tandrio", "-p", "--bypass", "--resume", "--api", "messages", "hello",
    ])
    .unwrap();
    assert!(c.print && c.bypass);
    assert_eq!(c.resume, Some(None));
    assert_eq!(c.api.as_deref(), Some("messages"));
    assert_eq!(c.prompt.as_deref(), Some("hello"));
}

#[test]
fn cli_bypass_aliases() {
    for flag in ["--bypass", "--yolo", "--always-approve"] {
        let c = Cli::try_parse_from(["tandrio", flag]).unwrap();
        assert!(c.bypass, "{flag} should enable bypass");
    }
    assert!(Cli::try_parse_from(["tandrio", "--yes"]).is_err());
}

#[test]
fn cli_resume_replaces_continue() {
    let c = Cli::try_parse_from(["tandrio", "--resume"]).unwrap();
    assert_eq!(c.resume, Some(None));
    assert!(Cli::try_parse_from(["tandrio", "--continue"]).is_err());
}

#[test]
fn cli_parses_resume_id() {
    let c = Cli::try_parse_from(["tandrio", "--resume", "abc123"]).unwrap();
    assert_eq!(c.resume, Some(Some("abc123".into())));
    assert_eq!(c.prompt, None);

    let c = Cli::try_parse_from(["tandrio", "--resume", "-p", "hello"]).unwrap();
    assert_eq!(c.resume, Some(None));
    assert!(c.print);
    assert_eq!(c.prompt.as_deref(), Some("hello"));
}

#[test]
fn cli_parses_accept_edits() {
    let cli = Cli::try_parse_from(["tandrio", "--accept-edits"]).unwrap();
    assert!(cli.accept_edits);
}

#[test]
fn cli_parses_max_turns() {
    let c = Cli::try_parse_from(["tandrio", "-p", "--max-turns", "3", "hello"]).unwrap();
    assert_eq!(c.max_turns, Some(3));
    assert!(Cli::try_parse_from(["tandrio", "--max-turns", "0"]).is_err());
}

#[test]
fn context_budget_config_respects_cli_env_file_precedence() {
    let file = r#"
api_key = "k"
context_window = 100000
max_completion_tokens = 2048
auto_compact_threshold_percent = 70
"#;
    let env = EnvSnapshot {
        context_window: Some(200_000),
        max_completion_tokens: Some(4_096),
        auto_compact_threshold_percent: Some(75),
        ..key_env()
    };
    let mut cli = empty_cli();
    cli.context_window = Some(300_000);
    cli.max_completion_tokens = Some(8_192);
    cli.auto_compact_threshold_percent = Some(80);
    let cfg = load_config(&cli, &env, Some(file)).unwrap();
    assert_eq!(cfg.context_window, 300_000);
    assert!(cfg.context_window_overridden);
    assert_eq!(cfg.max_completion_tokens, 8_192);
    assert!(cfg.max_completion_tokens_overridden);
    assert_eq!(cfg.auto_compact_threshold_percent, 80);
    assert!(Cli::try_parse_from(["tandrio", "--auto-compact-threshold", "0"]).is_err());
}

#[test]
fn missing_key_is_config_error() {
    let err = load_config(&empty_cli(), &EnvSnapshot::default(), None).unwrap_err();
    assert!(matches!(err, ConfigError::MissingApiKey));
}

#[test]
fn env_overrides_file_and_cli_overrides_env() {
    let file = r#"
api = "responses"
base_url = "https://file.example/v1"
api_key = "file-key"
model = "file-model"
"#;
    let env = EnvSnapshot {
        api_key: Some("env-key".into()),
        base_url: Some("https://env.example/v1".into()),
        model: Some("env-model".into()),
        ..Default::default()
    };
    let mut cli = empty_cli();
    cli.model = Some("cli-model".into());
    let cfg = load_config(&cli, &env, Some(file)).unwrap();
    assert_eq!(cfg.api, ApiBackend::Responses);
    assert_eq!(cfg.api_key.as_deref(), Some("env-key"));
    assert_eq!(cfg.base_url, "https://env.example/v1");
    assert_eq!(cfg.model, "cli-model");
    assert_eq!(cfg.auth, AuthScheme::Bearer);
    assert!(!cfg.context_window_overridden);
    assert!(!cfg.max_completion_tokens_overridden);
}

#[test]
fn messages_defaults_x_api_key() {
    let mut cli = empty_cli();
    cli.api = Some("messages".into());
    let cfg = load_config(
        &cli,
        &EnvSnapshot {
            api_key: Some("k".into()),
            ..Default::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(cfg.auth, AuthScheme::XApiKey);
}

#[test]
fn bad_api_and_bad_base_url() {
    let mut cli = empty_cli();
    cli.api = Some("nope".into());
    assert!(matches!(
        load_config(&cli, &key_env(), None),
        Err(ConfigError::BadApi(_))
    ));
    cli = empty_cli();
    cli.base_url = Some("ftp://x".into());
    assert!(matches!(
        load_config(&cli, &key_env(), None),
        Err(ConfigError::BadBaseUrl(_))
    ));
}

#[test]
fn write_config_with_key_is_0600() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    write_config_atomic(&path, "api_key = \"x\"\n", true).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn write_skills_disabled_preserves_comments_and_other_keys() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "# keep me\napi_key = \"x\"\n\n[skills]\n# paths stay\npaths = [\"~/extra\"]\n",
    )
    .unwrap();
    write_skills_disabled(&path, "review", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("# keep me"), "{text}");
    assert!(text.contains("paths = [\"~/extra\"]"), "{text}");
    assert!(text.contains("review"), "{text}");
    write_skills_disabled(&path, "review", true).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("disabled"), "{text}");
    assert!(!text.contains("\"review\""), "{text}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn write_skills_disabled_rejects_non_array_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[skills]\ndisabled = \"review\"\n").unwrap();
    let err = write_skills_disabled(&path, "other", false).unwrap_err();
    assert!(matches!(err, SkillsDisabledError::DisabledNotArray));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "[skills]\ndisabled = \"review\"\n"
    );
}

#[test]
fn write_skills_disabled_creates_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tandrio").join("config.toml");
    write_skills_disabled(&path, "review", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("[skills]"), "{text}");
    assert!(text.contains("review"), "{text}");
}

#[test]
fn write_skills_disabled_normalizes_and_matches_title_case() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[skills]\ndisabled = [\"Presentations\"]\n").unwrap();
    write_skills_disabled(&path, "presentations", true).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(!text.contains("Presentations"), "{text}");
    write_skills_disabled(&path, "Presentations", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"presentations\""), "{text}");
    assert!(!text.contains("\"Presentations\""), "{text}");

    std::fs::write(&path, "[skills]\ndisabled = [\"Presentations\"]\n").unwrap();
    write_skills_disabled(&path, "presentations", false).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("\"presentations\""), "{text}");
    assert!(!text.contains("\"Presentations\""), "{text}");
}

#[test]
fn auth_none_allows_missing_api_key() {
    let file = r#"
auth = "none"
base_url = "http://192.168.1.107:7225/v1"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(cfg.auth, AuthScheme::None);
    assert_eq!(cfg.api_key, None);
}

#[test]
fn auth_api_key_follows_backend_and_requires_a_key() {
    for (api, scheme) in [
        ("messages", AuthScheme::XApiKey),
        ("responses", AuthScheme::Bearer),
        ("chat_completions", AuthScheme::Bearer),
    ] {
        let file = format!("api = '{api}'\nauth = 'api_key'\n");
        let err = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file)).unwrap_err();
        assert_eq!(err, ConfigError::MissingApiKey);
        let cfg = load_config(&empty_cli(), &key_env(), Some(&file)).unwrap();
        assert_eq!(cfg.auth, scheme);
    }
}

#[test]
fn messages_relay_can_supply_its_own_bearer_header() {
    let file = r#"
api = "messages"
auth = "none"
headers = { Authorization = "Bearer $RELAY_TOKEN" }
"#;
    let cfg = load_config(&empty_cli(), &key_env(), Some(file)).unwrap();
    assert_eq!(cfg.auth, AuthScheme::None);
    assert_eq!(
        cfg.headers,
        [("Authorization".into(), "Bearer $RELAY_TOKEN".into())]
    );
}

#[test]
fn auth_rejects_unknown_modes_and_removed_field() {
    for mode in ["bearer", "x_api_key", "", "magic"] {
        let file = format!("auth = '{mode}'");
        assert_eq!(
            load_config(&empty_cli(), &key_env(), Some(&file)).unwrap_err(),
            ConfigError::BadAuth,
        );
    }
    for file in [
        "auth_scheme = 'none'",
        "auth = 'none'\nauth_scheme = 'bearer'",
        "[[providers]]\nid = 'relay'\nauth_scheme = 'x_api_key'",
        "auth = 'none'\nproviders = [{ id = 'other', auth_scheme = 'none' }]",
    ] {
        let err = load_config(&empty_cli(), &key_env(), Some(file)).unwrap_err();
        assert_eq!(err, ConfigError::RemovedAuthScheme);
        let message = err.startup_diagnostic().format_single_line();
        assert!(message.contains("auth_scheme was removed"));
        assert!(
            message.contains("api_key") && message.contains("none"),
            "{message}"
        );
    }
}

#[test]
fn messages_does_not_inject_anthropic_version_header() {
    let mut cli = empty_cli();
    cli.api = Some("messages".into());
    let cfg = load_config(&cli, &key_env(), None).unwrap();
    assert!(cfg.headers.is_empty());
}

#[test]
fn explicit_anthropic_version_is_preserved() {
    let file = r#"
api = "messages"
api_key = "k"
headers = { "anthropic-version" = "2025-01-01" }
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg.headers,
        vec![("anthropic-version".to_string(), "2025-01-01".to_string())]
    );
}

#[test]
fn extra_headers_and_query_params_are_parsed() {
    let file = r#"
api_key = "k"
headers = { "x-tenant" = "acme" }
query_params = { "api-version" = "2024-05-01" }
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg.headers,
        vec![("x-tenant".to_string(), "acme".to_string())]
    );
    assert_eq!(
        cfg.query_params,
        vec![("api-version".to_string(), "2024-05-01".to_string())]
    );
}

#[test]
fn invalid_header_name_is_config_error() {
    let file = r#"
api_key = "k"
headers = { "bad name" = "v" }
"#;
    assert!(matches!(
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)),
        Err(ConfigError::BadHeader(_))
    ));
}

#[test]
fn headers_top_level_are_parsed_unresolved() {
    let mut _guard =
        EnvGuard::set_blocking("TANDRIO_TEST_TOP_UNRESOLVED_HEADER", "expanded-from-env");
    _guard.unset("TANDRIO_TEST_TOP_UNSET_HEADER");
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let other_marker = dir.path().join("ran_other");
    let cmd = format!("!touch '{}'", marker.display());
    let other_cmd = format!("!touch '{}'", other_marker.display());
    let cmd_toml = serde_json::to_string(&cmd).unwrap();
    let other_cmd_toml = serde_json::to_string(&other_cmd).unwrap();
    let file = format!(
        r#"
api_key = "k"
headers = {{ "x-lit" = "literal-value", "x-env" = "TANDRIO_TEST_TOP_UNRESOLVED_HEADER", "x-unset" = "TANDRIO_TEST_TOP_UNSET_HEADER", "x-cmd" = {cmd_toml} }}

[[providers]]
id = "other"
base_url = "https://other.example/v1"
api_key = "k-other"
headers = {{ "x-other-env" = "TANDRIO_TEST_TOP_UNRESOLVED_HEADER", "x-other-cmd" = {other_cmd_toml} }}

[[providers.models]]
id = "m-other"
"#
    );
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file)).unwrap();
    assert_eq!(cfg.route_name, "default");
    assert_eq!(
        cfg.headers,
        vec![
            ("x-cmd".to_string(), cmd),
            (
                "x-env".to_string(),
                "TANDRIO_TEST_TOP_UNRESOLVED_HEADER".to_string()
            ),
            ("x-lit".to_string(), "literal-value".to_string()),
            (
                "x-unset".to_string(),
                "TANDRIO_TEST_TOP_UNSET_HEADER".to_string()
            ),
        ]
    );
    assert!(
        !marker.exists(),
        "command must not execute during config load"
    );
    assert!(
        !other_marker.exists(),
        "unselected provider command must not execute during config load"
    );
    let other = cfg
        .catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == "other")
        .expect("unselected provider should stay in catalog");
    assert_eq!(
        other.headers,
        vec![
            ("x-other-cmd".to_string(), other_cmd),
            (
                "x-other-env".to_string(),
                "TANDRIO_TEST_TOP_UNRESOLVED_HEADER".to_string()
            ),
        ]
    );
}

#[test]
fn headers_model_level_overrides_provider_level_case_insensitively() {
    let file = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"
headers = { "X-Tenant" = "p", "X-Only" = "p" }

[[providers.models]]
id = "m"
headers = { "x-tenant" = "m" }
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(cfg.headers.len(), 2);
    assert!(cfg
        .headers
        .contains(&("x-tenant".to_string(), "m".to_string())));
    assert!(cfg
        .headers
        .contains(&("X-Only".to_string(), "p".to_string())));
    assert!(!cfg.headers.iter().any(|(name, _)| name == "X-Tenant"));
}

#[test]
fn headers_model_level_applies_only_to_that_model() {
    let file = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"
headers = { "x-p" = "base" }

[[providers.models]]
id = "m1"
headers = { "x-m" = "1" }

[[providers.models]]
id = "m2"
"#;
    let cfg_m1 = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg_m1.headers,
        vec![
            ("x-p".to_string(), "base".to_string()),
            ("x-m".to_string(), "1".to_string()),
        ]
    );
    let provider = &cfg_m1.catalog.providers[0];
    assert_eq!(
        provider.models[0].headers,
        vec![("x-m".to_string(), "1".to_string())]
    );
    assert!(provider.models[1].headers.is_empty());

    let mut cli_m2 = empty_cli();
    cli_m2.model = Some("p/m2".into());
    let cfg_m2 = load_config(&cli_m2, &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg_m2.headers,
        vec![("x-p".to_string(), "base".to_string())]
    );
}

#[test]
fn headers_duplicate_case_variants_are_config_error() {
    let top_level = r#"
api_key = "k"
model = "m"
headers = { "x-tenant" = "a", "X-Tenant" = "b" }
"#;
    assert!(matches!(
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(top_level)),
        Err(ConfigError::BadHeader(_))
    ));

    let named = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"
headers = { "x-tenant" = "a", "X-Tenant" = "b" }

[[providers.models]]
id = "m"
"#;
    assert!(matches!(
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(named)),
        Err(ConfigError::BadHeader(_))
    ));

    let model_dup = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"

[[providers.models]]
id = "bad-m"
headers = { "x-model" = "a", "X-Model" = "b" }

[[providers.models]]
id = "good-m"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(model_dup)).unwrap();
    assert_eq!(cfg.model, "good-m");
    assert!(cfg
        .catalog
        .warnings
        .iter()
        .any(|warning| warning.contains("invalid header for model")));
}

#[test]
fn headers_protected_header_is_config_error() {
    for protected in ["Content-Type", "host", "Transfer-Encoding"] {
        let file = format!(
            r#"
api_key = "k"
headers = {{ "{protected}" = "val" }}
"#
        );
        assert!(
            matches!(
                load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file)),
                Err(ConfigError::BadHeader(_))
            ),
            "protected header {protected} should fail load_config"
        );
    }
}

#[test]
fn headers_invalid_name_at_provider_is_config_error() {
    let top_level = r#"
api_key = "k"
headers = { "bad name" = "v" }
"#;
    assert!(matches!(
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(top_level)),
        Err(ConfigError::BadHeader(_))
    ));

    let named = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"
headers = { "bad name" = "v" }

[[providers.models]]
id = "m"
"#;
    assert!(matches!(
        load_config(&empty_cli(), &EnvSnapshot::default(), Some(named)),
        Err(ConfigError::BadHeader(_))
    ));
}

#[test]
fn headers_invalid_name_at_model_drops_model_with_warning() {
    let file = r#"
[[providers]]
id = "p"
base_url = "https://p.example/v1"
api_key = "k"

[[providers.models]]
id = "bad-m"
headers = { "bad name" = "v" }

[[providers.models]]
id = "good-m"
headers = { "x-ok" = "1" }
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(cfg.model, "good-m");
    assert_eq!(cfg.catalog.providers[0].models.len(), 1);
    assert_eq!(cfg.catalog.providers[0].models[0].id, "good-m");
    assert!(cfg
        .catalog
        .warnings
        .iter()
        .any(|warning| warning.contains("invalid header for model")));
}

#[test]
fn headers_legacy_keys_warn_and_merge_as_compatibility_layer() {
    let file = r#"
[[providers]]
id = "relay"
base_url = "https://relay.example/v1"
api_key = "k"
extra_headers = { "x-old" = "old-val", "x-bang" = "!lit", "x-dollar" = "$100", "x-override" = "from-extra" }
env_http_headers = { "x-env" = "TANDRIO_LEGACY_ENV_TOK", "x-override" = "OVERRIDE_ENV" }
headers = { "x-new" = "new-val", "X-Override" = "from-headers" }

[[providers.models]]
id = "m"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg.headers,
        vec![
            ("x-bang".to_string(), "$!lit".to_string()),
            ("x-dollar".to_string(), "$$100".to_string()),
            ("x-old".to_string(), "old-val".to_string()),
            ("X-Override".to_string(), "from-headers".to_string()),
            ("x-env".to_string(), "${TANDRIO_LEGACY_ENV_TOK}".to_string()),
            ("x-new".to_string(), "new-val".to_string()),
        ]
    );
    let extra_warn = "provider relay: extra_headers is deprecated; use headers";
    let env_warn =
        "provider relay: env_http_headers is deprecated; use headers with \"$VAR\" or \"${VAR}\"";
    assert_eq!(
        cfg.catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == extra_warn)
            .count(),
        1,
        "{:?}",
        cfg.catalog.warnings
    );
    assert_eq!(
        cfg.catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == env_warn)
            .count(),
        1,
        "{:?}",
        cfg.catalog.warnings
    );
    assert_eq!(cfg.catalog.warnings.len(), 2, "{:?}", cfg.catalog.warnings);
}

#[test]
fn headers_legacy_top_level_warns_without_default_provider() {
    let file = r#"
extra_headers = { "x-top-old" = "1" }
env_http_headers = { "x-top-env" = "TANDRIO_MISSING_TOP_ENV" }

[[providers]]
id = "openai"
base_url = "https://openai.example/v1"
api_key = "k"

[[providers.models]]
id = "gpt-5"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(
        cfg.catalog
            .providers
            .iter()
            .map(|provider| provider.route_name.as_str())
            .collect::<Vec<_>>(),
        vec!["openai"]
    );
    assert!(cfg.headers.is_empty());
    let default_extra = "provider default: extra_headers is deprecated; use headers";
    let default_env =
        "provider default: env_http_headers is deprecated; use headers with \"$VAR\" or \"${VAR}\"";
    assert_eq!(
        cfg.catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == default_extra)
            .count(),
        1,
        "{:?}",
        cfg.catalog.warnings
    );
    assert_eq!(
        cfg.catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == default_env)
            .count(),
        1,
        "{:?}",
        cfg.catalog.warnings
    );

    let with_broken_provider = format!(
        r#"{file}
[[providers]]
id = "broken"
base_url = 123
extra_headers = {{ "x-broken-old" = "1" }}
env_http_headers = {{ "x-broken-env" = "2" }}

[[providers]]
extra_headers = {{ "x-anon-old" = "1" }}
"#
    );
    let broken_cfg = load_config(
        &empty_cli(),
        &EnvSnapshot::default(),
        Some(&with_broken_provider),
    )
    .unwrap();
    assert_eq!(
        broken_cfg
            .catalog
            .providers
            .iter()
            .map(|provider| provider.route_name.as_str())
            .collect::<Vec<_>>(),
        vec!["openai"]
    );
    for expected in [
        default_extra,
        default_env,
        "provider broken: extra_headers is deprecated; use headers",
        "provider broken: env_http_headers is deprecated; use headers with \"$VAR\" or \"${VAR}\"",
        "provider <unknown>: extra_headers is deprecated; use headers",
    ] {
        assert_eq!(
            broken_cfg
                .catalog
                .warnings
                .iter()
                .filter(|warning| warning.as_str() == expected)
                .count(),
            1,
            "missing or duplicated warning '{expected}': {:?}",
            broken_cfg.catalog.warnings
        );
    }
    assert!(broken_cfg
        .catalog
        .warnings
        .iter()
        .any(|warning| warning.starts_with("invalid provider: broken.")
            && warning.contains("base_url")));

    let provider_catalog =
        tandrio::load_provider_catalog(Some(&with_broken_provider), "gpt-5").unwrap();
    assert_eq!(
        provider_catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == default_extra)
            .count(),
        1,
        "{:?}",
        provider_catalog.warnings
    );
    assert_eq!(
        provider_catalog
            .warnings
            .iter()
            .filter(|warning| warning.as_str() == default_env)
            .count(),
        1,
        "{:?}",
        provider_catalog.warnings
    );
}

#[test]
fn discovery_and_stream_options_are_configurable() {
    let file = r#"
api_key = "k"
model_discovery = false
models_url = "https://catalog.example/v1/models"
models_inherit_request_config = true
include_stream_options = false
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert!(!cfg.model_discovery);
    assert_eq!(
        cfg.models_url.as_deref(),
        Some("https://catalog.example/v1/models")
    );
    assert!(cfg.models_inherit_request_config);
    assert!(!cfg.include_stream_options);

    let cfg = load_config(&empty_cli(), &key_env(), None).unwrap();
    assert!(cfg.model_discovery);
    assert_eq!(cfg.models_url, None);
    assert!(!cfg.models_inherit_request_config);
    assert!(cfg.include_stream_options);
}

#[test]
fn bad_models_url_is_config_error() {
    for url in ["ftp://x", "https://["] {
        let file = format!("api_key = \"k\"\nmodels_url = \"{url}\"\n");
        assert!(matches!(
            load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file)),
            Err(ConfigError::BadModelsUrl(_))
        ));
    }
}

#[test]
fn provider_catalog_rejects_root_datetime_marker() {
    let provider = r#"
[[providers]]
id = "fixture"
api = "chat_completions"
base_url = "https://example.invalid/v1"
auth = "none"
models = [{ id = "fixture-model" }]
"#;
    let catalog = tandrio::load_provider_catalog(Some(provider), "current").unwrap();
    assert_eq!(catalog.providers[0].route_name, "fixture");
    assert_eq!(catalog.providers[0].models[0].id, "fixture-model");

    for value in ["ordinary string", "2026-12-09"] {
        let text = format!("'$__toml_private_datetime' = '{value}'\n{provider}");
        assert_eq!(
            tandrio::load_provider_catalog(Some(&text), "current").unwrap_err(),
            ConfigError::InvalidToml,
            "marker value {value}"
        );
    }
}

#[test]
fn load_model_catalog_reads_entries_and_last_duplicate_wins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
model = "startup-model"

[[models]]
id = "gpt-5"
name = "GPT-5"
context_window = 256000
max_completion_tokens = 8192

[[models]]
id = "gpt-5-mini"
context_window = 128000
max_completion_tokens = 4096

[[models]]
id = " gpt-5 "
name = "GPT-5 last"
"#,
    )
    .unwrap();

    let loaded = load_model_catalog(&path, "current").unwrap();
    assert_eq!(
        loaded.entries,
        vec![
            ModelCatalogEntry {
                id: "gpt-5".into(),
                name: "GPT-5 last".into(),
                context_window: None,
                max_completion_tokens: None,
                parallel_tool_calls: None,
            },
            ModelCatalogEntry {
                id: "gpt-5-mini".into(),
                name: "gpt-5-mini".into(),
                context_window: Some(128000),
                max_completion_tokens: Some(4096),
                parallel_tool_calls: None,
            },
        ]
    );
    assert_eq!(
        loaded.warnings,
        vec![
            "duplicate model id: gpt-5. Give each model a unique id within its provider."
                .to_string()
        ]
    );

    let cfg = load_config(
        &empty_cli(),
        &key_env(),
        Some(&std::fs::read_to_string(&path).unwrap()),
    )
    .unwrap();
    assert_eq!(cfg.model, "startup-model");
}

#[test]
fn load_model_catalog_missing_file_returns_current_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    let loaded = load_model_catalog(&path, "gpt-5").unwrap();
    assert_eq!(
        loaded.entries,
        vec![ModelCatalogEntry {
            id: "gpt-5".into(),
            name: "gpt-5".into(),
            context_window: None,
            max_completion_tokens: None,
            parallel_tool_calls: None,
        }]
    );
    assert!(loaded.warnings.is_empty());
}

#[test]
fn load_model_catalog_invalid_toml_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[[[ not toml").unwrap();
    let err = load_model_catalog(&path, "gpt-5").unwrap_err();
    assert!(
        err.contains("invalid TOML") && err.contains("config.toml:1:"),
        "{err}"
    );
}

#[test]
fn strict_toml_model_catalog_requires_string_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[[models]]\nid = 2026-12-09\n").unwrap();
    let err = load_model_catalog(&path, "gpt-5").unwrap_err();
    assert!(
        err.contains("invalid TOML") && err.contains("config.toml:2:"),
        "{err}"
    );

    std::fs::write(&path, "[[models]]\nid = '2026-12-09'\n").unwrap();
    let loaded = load_model_catalog(&path, "gpt-5").unwrap();
    assert_eq!(loaded.entries[0].id, "2026-12-09");
}

#[test]
fn strict_toml_model_catalog_ignores_unrelated_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[[models]]
id = "configured"

[unrelated]
"$__toml_private_datetime" = "ordinary string"
"#,
    )
    .unwrap();
    let loaded = load_model_catalog(&path, "gpt-5").unwrap();
    assert_eq!(loaded.entries[0].id, "configured");
}

#[test]
fn load_model_catalog_all_empty_ids_is_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[[models]]
id = "  "

[[models]]
id = ""
"#,
    )
    .unwrap();
    let err = load_model_catalog(&path, "gpt-5").unwrap_err();
    assert_eq!(
        err,
        "no valid model ids. Set a non-empty string id in each [[models]] entry in config.toml."
    );
}

#[test]
fn load_model_catalog_without_models_section_returns_current_model() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "model = \"file-model\"\napi_key = \"k\"\n").unwrap();
    let loaded = load_model_catalog(&path, "current").unwrap();
    assert_eq!(
        loaded.entries,
        vec![ModelCatalogEntry {
            id: "current".into(),
            name: "current".into(),
            context_window: None,
            max_completion_tokens: None,
            parallel_tool_calls: None,
        }]
    );
    assert!(loaded.warnings.is_empty());
}

#[tokio::test]
async fn run_missing_key_exits_2() {
    assert_eq!(
        run_with(empty_cli(), EnvSnapshot::default(), tempfile_home()).await,
        2
    );
}

#[test]
fn resolve_resume_path_none_when_flag_off() {
    assert_eq!(
        resolve_resume_path(false, Some(PathBuf::from("/tmp/a.jsonl"))).unwrap(),
        None
    );
}

#[test]
fn resolve_resume_path_errors_when_flag_on_and_missing() {
    assert!(matches!(
        resolve_resume_path(true, None),
        Err(ResumeError::NotFound)
    ));
}

#[test]
fn resolve_resume_path_returns_latest_when_flag_on() {
    let p = PathBuf::from("/tmp/a.jsonl");
    assert_eq!(resolve_resume_path(true, Some(p.clone())).unwrap(), Some(p));
}

#[test]
fn launch_plan_resume_without_print_still_sets_resume_path() {
    let mut cli = empty_cli();
    cli.resume = Some(None);
    cli.print = false;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(!plan.print);
    assert_eq!(plan.resume_path, Some(p));
}

#[test]
fn launch_plan_resume_with_print_shares_same_resume_path() {
    let mut cli = empty_cli();
    cli.resume = Some(None);
    cli.print = true;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(plan.print);
    assert_eq!(plan.resume_path, Some(p));
}

#[test]
fn lookup_resume_path_by_id_not_latest() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let older_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let newer_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let older = dir.join(format!("{older_id}.jsonl"));
    let newer = dir.join(format!("{newer_id}.jsonl"));
    std::fs::write(&older, "").unwrap();
    let listed = loop {
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(&newer, "").unwrap();
        let listed = chat::list_session_paths(&dir).unwrap();
        if listed.first() == Some(&newer) {
            break listed;
        }
    };
    assert_eq!(listed, vec![newer.clone(), older.clone()]);

    let latest = lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap_err();
    assert!(matches!(latest, ResumeError::NotFound));

    let by_id =
        lookup_resume_path(Some(home.path()), cwd.path(), &Some(Some(older_id.into()))).unwrap();
    assert_eq!(by_id, Some(older));

    let err =
        lookup_resume_path(Some(home.path()), cwd.path(), &Some(Some("zzz".into()))).unwrap_err();
    assert!(matches!(err, ResumeError::Lookup(msg) if msg.contains("no session to resume: zzz")));
}

#[test]
fn lookup_resume_path_latest_skips_empty_newer_session() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    let older_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    let newer_id = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    let older = dir.join(format!("{older_id}.jsonl"));
    let newer = dir.join(format!("{newer_id}.jsonl"));
    std::fs::write(
        &older,
        "{\"schema_version\":2}\n{\"type\":\"user\",\"content\":\"keep me\"}\n",
    )
    .unwrap();
    let listed = loop {
        std::thread::sleep(std::time::Duration::from_millis(2));
        std::fs::write(&newer, "{\"schema_version\":2}\n").unwrap();
        let listed = chat::list_session_paths(&dir).unwrap();
        if listed.first() == Some(&newer) {
            break listed;
        }
    };
    assert_eq!(listed, vec![newer, older.clone()]);
    let latest = lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap();
    assert_eq!(latest, Some(older));
}

fn empty_cfg() -> tandrio::AppConfig {
    load_config(&empty_cli(), &key_env(), None).unwrap()
}

#[test]
fn empty_config_defaults_sensitive_deny_and_write_boundary() {
    let cfg = empty_cfg();
    assert_eq!(cfg.follow_up_behavior, FollowUpBehavior::Steer);
    assert!(!cfg.disable_default_deny);
    assert!(cfg.enforce_workspace_boundary);
    assert!(!cfg.bash_requires_sandbox);
    let cwd = tempfile::tempdir().unwrap();
    let policy = session_policy_from_app_config(&cfg, cwd.path()).unwrap();
    assert!(policy.enforce_workspace_boundary);
    assert!(policy.bash_verdict().is_none());
    assert!(policy
        .policy
        .evaluate(&ToolAccess::Bash("echo hi".into()), cwd.path())
        .is_none());
    assert!(matches!(
        policy
            .policy
            .evaluate(&ToolAccess::Read(Some(cwd.path().join(".env"))), cwd.path()),
        Some(PolicyVerdict::Deny(_))
    ));
    assert!(!tools::within_write_boundary(
        std::path::Path::new("/etc/passwd"),
        cwd.path(),
        &policy.writable_roots
    ));
}

fn unused_sampler_config() -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "gpt-5".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
        header_values: Default::default(),
        command_cwd: None,
        query_params: Vec::new(),
        context_window: 256_000,
        context_window_overridden: true,
        max_completion_tokens: 8_192,
        max_completion_tokens_overridden: true,
        parallel_tool_calls: None,
        parallel_tool_calls_overridden: false,
        auto_compact_threshold_percent: 85,
        model_discovery: false,
        models_url: None,
        models_inherit_request_config: false,
        prompt_cache: Default::default(),
        prompt_cache_overrides: Default::default(),
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "gpt-5",
            "https://example.invalid/v1",
        )
        .unwrap(),
    }
}

fn write_resume_jsonl(path: &Path) {
    std::fs::write(path, "{\"type\":\"system\",\"content\":\"sys\"}\n").unwrap();
}

fn empty_config_wiring(cwd: &Path) -> SessionWiring {
    let policy = session_policy_from_app_config(&empty_cfg(), cwd).unwrap();
    SessionWiring::new(ProviderScope::new(
        ApiBackend::ChatCompletions,
        "caller-scope",
        "gpt-5",
    ))
    .with_policy(policy)
}

fn assert_empty_config_session_policy(policy: &SessionPolicy, cwd: &Path) {
    assert!(policy.enforce_workspace_boundary);
    assert!(policy.bash_verdict().is_none());
    assert!(
        policy
            .policy
            .evaluate(&ToolAccess::Bash("echo hi".into()), cwd)
            .is_none(),
        "empty-config bash echo hi must not be denied by bash_verdict/policy"
    );
    assert!(matches!(
        policy
            .policy
            .evaluate(&ToolAccess::Read(Some(cwd.join(".env"))), cwd),
        Some(PolicyVerdict::Deny(_))
    ));
}

async fn spawn_empty_config_host(cwd: PathBuf) -> shell::SessionHandle {
    let resume = cwd.join("session.jsonl");
    write_resume_jsonl(&resume);
    let wiring = empty_config_wiring(&cwd);
    AgentHost::new_session_with_max_turns(
        cwd,
        unused_sampler_config(),
        Arc::new(AtomicPermission::allow_all()),
        Some(resume),
        None,
        wiring,
    )
    .await
    .expect("new_session_with_max_turns should spawn without sampling")
}

#[tokio::test]
async fn empty_config_policy_survives_wiring_clone_used_by_clear() {
    let dir = tempfile::tempdir().unwrap();
    let handle = spawn_empty_config_host(dir.path().to_path_buf()).await;
    let next_cwd = handle.cwd();
    let next_resume = next_cwd.join("cleared.jsonl");
    write_resume_jsonl(&next_resume);
    let wiring = empty_config_wiring(&next_cwd);
    let (new_handle, _events) = handle_clear(&handle, false, move || {
        AgentHost::new_session_with_max_turns(
            next_cwd,
            unused_sampler_config(),
            Arc::new(AtomicPermission::allow_all()),
            Some(next_resume),
            None,
            wiring,
        )
    })
    .await
    .expect("handle_clear should rebuild via new_session_with_max_turns");
    assert_empty_config_session_policy(new_handle.policy(), &new_handle.cwd());
    let outside = tempfile::tempdir().unwrap();
    assert!(!tools::within_write_boundary(
        &outside.path().join("escaped.txt"),
        &new_handle.cwd(),
        &new_handle.policy().writable_roots
    ));
    new_handle.send(SessionCommand::Shutdown);
}

#[test]
fn invalid_permission_glob_is_config_error() {
    let file = r#"
api_key = "k"
[[permission.rules]]
action = "deny"
tool = "read"
pattern = "["
"#;
    let cfg = load_config(&empty_cli(), &key_env(), Some(file)).unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let err = session_policy_from_app_config(&cfg, cwd.path()).unwrap_err();
    assert!(matches!(err, ConfigError::BadPermissionRule(_)));
}

#[test]
fn workspace_file_config_empty_enforces_boundary() {
    let file = "api_key = \"k\"\n";
    let cfg = load_config(&empty_cli(), &key_env(), Some(file)).unwrap();
    assert!(cfg.enforce_workspace_boundary);
    assert!(!cfg.bash_requires_sandbox);
}

#[tokio::test]
async fn empty_config_allows_bash() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1").unwrap();
    let handle = spawn_empty_config_host(dir.path().to_path_buf()).await;
    assert_empty_config_session_policy(handle.policy(), &handle.cwd());
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn empty_config_enforces_write_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escaped.txt");
    let handle = spawn_empty_config_host(dir.path().to_path_buf()).await;
    assert!(handle.policy().enforce_workspace_boundary);
    assert!(!tools::within_write_boundary(
        &target,
        &handle.cwd(),
        &handle.policy().writable_roots
    ));
    assert!(!target.exists());
    handle.send(SessionCommand::Shutdown);
}

fn completed_text(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn completed_with_calls(content: &str, tool_calls: Vec<ToolCall>) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(content, tool_calls),
    }])
}

fn tool_call(id: &str, name: &str, arguments: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.into(),
    }
}

async fn prompt_and_wait(
    handle: &shell::SessionHandle,
    prompt_id: &str,
    text: &str,
) -> TurnOutcome {
    let (tx, rx) = oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: prompt_id.into(),
        text: text.into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt oneshot timed out")
        .unwrap()
}

#[tokio::test]
async fn empty_app_config_allows_bash_and_enforces_write_boundary() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "TANDRIO_TEST_MARKER=1").unwrap();
    let wiring_handle = spawn_empty_config_host(dir.path().to_path_buf()).await;
    assert_empty_config_session_policy(wiring_handle.policy(), &wiring_handle.cwd());
    wiring_handle.send(SessionCommand::Shutdown);

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escaped.txt");
    let write_args = format!(
        r#"{{"file_path":"{}","content":"escaped"}}"#,
        target.display()
    );
    let cwd = dir.path().to_path_buf();
    let policy = session_policy_from_app_config(&empty_cfg(), &cwd).unwrap();
    let chat = ChatStateHandle::spawn(cwd.join("empty-exec.jsonl"), "sys".into())
        .await
        .unwrap();
    let (sampler, _) = scripted_handle(vec![
        completed_with_calls(
            "",
            vec![
                tool_call("c1", "bash", r#"{"command":"echo hi"}"#),
                tool_call("c2", "read_file", r#"{"file_path":".env"}"#),
                tool_call("c3", "write_file", &write_args),
            ],
        ),
        completed_text("done"),
    ]);
    let handle = AgentHost::new_session_with_handles_and_max_turns(
        cwd.clone(),
        sampler,
        chat.clone(),
        Arc::new(AtomicPermission::allow_all()),
        empty_config_wiring(&cwd),
        None,
    );
    assert_empty_config_session_policy(handle.policy(), &handle.cwd());
    assert!(handle.policy().bash_verdict().is_none());
    assert!(policy.bash_verdict().is_none());
    let outcome = prompt_and_wait(&handle, "p1", "probe defaults").await;
    assert_eq!(
        outcome,
        TurnOutcome::Completed {
            final_text: "done".into()
        }
    );
    let results: Vec<String> = chat
        .items()
        .await
        .unwrap()
        .iter()
        .filter_map(|item| match item {
            ConversationItem::ToolResult(result) => Some(result.content.clone()),
            _ => None,
        })
        .collect();
    assert!(
        results.iter().any(|content| content.contains("hi")),
        "empty-config bash echo hi must run: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|content| content.starts_with("permission denied")
                && (content.contains(".env") || content.contains("denied"))),
        "read .env must Deny: {results:?}"
    );
    assert!(
        results
            .iter()
            .any(|content| content.contains("permission denied")
                && (content.contains("writable")
                    || content.contains("outside")
                    || content.contains("denied"))),
        "cwd-outside write_file must Deny: {results:?}"
    );
    assert!(
        !target.exists(),
        "denied write_file must not create the file"
    );
    handle.send(SessionCommand::Shutdown);
}

const TASK6_KEY: &str = "TANDRIO_TASK6_KEY";
const ENV_V1: &str = "env-secret-v1";
const ENV_V2: &str = "env-secret-v2";
const INLINE_KEY: &str = "inline-api-key-secret";
const HEADER_SECRET: &str = "header-secret-value";
const QUERY_SECRET: &str = "query-secret-value";
const MCP_ARG: &str = "mcp-arg-secret";
const MCP_ENV: &str = "mcp-env-secret";
const MCP_HEADER: &str = "mcp-header-secret";
const MCP_URL_SECRET: &str = "mcp-url-secret";

const SOURCE_FIXTURE: &str = r#"
[[providers]]
id = "envy"
api = "chat_completions"
base_url = "https://envy.example/v1"
api_key_env = "TANDRIO_TASK6_KEY"
headers = { "x-tenant" = "header-secret-value" }
query_params = { "token" = "query-secret-value" }

[[providers.models]]
id = "env-model"
context_window = 111111
max_completion_tokens = 2222

[[providers]]
id = "filed"
api = "chat_completions"
base_url = "https://filed.example/v1"
api_key = "inline-api-key-secret"

[[providers.models]]
id = "filed-model"
context_window = 333333
max_completion_tokens = 4444

[mcp_servers.docs]
command = "docs-bin"
args = ["--token", "mcp-arg-secret"]
env = { DOCS_TOKEN = "mcp-env-secret" }
startup_timeout_sec = 1
tool_timeout_sec = 1

[mcp_servers.web]
url = "http://127.0.0.1:9/mcp-url-secret"
headers = { Authorization = "Bearer mcp-header-secret" }
startup_timeout_sec = 1
tool_timeout_sec = 1
"#;

struct EnvGuard {
    _lock: tokio::sync::MutexGuard<'static, ()>,
    entries: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set_blocking(key: &'static str, value: &str) -> Self {
        let mut guard = Self {
            _lock: crate::ENV_LOCK.blocking_lock(),
            entries: Vec::new(),
        };
        guard.put(key, value);
        guard
    }

    async fn set(key: &'static str, value: &str) -> Self {
        let mut guard = Self {
            _lock: crate::ENV_LOCK.lock().await,
            entries: Vec::new(),
        };
        guard.put(key, value);
        guard
    }

    fn record_previous(&mut self, key: &'static str) {
        if !self.entries.iter().any(|(existing, _)| *existing == key) {
            self.entries.push((key, std::env::var(key).ok()));
        }
    }

    fn put(&mut self, key: &'static str, value: &str) {
        self.record_previous(key);
        std::env::set_var(key, value);
    }

    fn unset(&mut self, key: &'static str) {
        self.record_previous(key);
        std::env::remove_var(key);
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.entries.drain(..).rev() {
            match previous {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }
}

fn blank_env() -> EnvSnapshot {
    EnvSnapshot::default()
}

fn source_cli() -> Cli {
    let mut cli = empty_cli();
    cli.model = Some("envy/env-model".into());
    cli
}

fn is_fingerprint(revision: &str) -> bool {
    revision.len() == 64 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn assert_no_secret_text(label: &str, blob: &str) {
    for secret in [
        ENV_V1,
        ENV_V2,
        INLINE_KEY,
        HEADER_SECRET,
        QUERY_SECRET,
        MCP_ARG,
        MCP_ENV,
        MCP_HEADER,
        MCP_URL_SECRET,
        "test-key",
        "sk-test-secret",
        "file-key-not-used",
        "hdr-secret-v1",
        "hdr-secret-v2",
    ] {
        assert!(
            !blob.contains(secret),
            "{label} contains secret {secret}: {blob}"
        );
    }
}

fn file_source(source: &ConfigSourceRef, path: &Path) -> bool {
    matches!(source, ConfigSourceRef::File { path: saved } if saved == path)
}

fn saved_route(
    provider: &str,
    model: &str,
    base_url: &str,
    context_window: u64,
) -> PersistedRouteSettings {
    PersistedRouteSettings {
        provider_id: provider.into(),
        model_id: model.into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        base_url: base_url.into(),
        context_window,
        max_completion_tokens: 8_192,
        context_window_overridden: true,
        max_completion_tokens_overridden: false,
        parallel_tool_calls: None,
        accepts_images: true,
        reasoning: false,
        thinking_level: None,
        thinking_map: std::collections::BTreeMap::new(),
        model_discovery: true,
        prompt_cache_overrides: None,
        include_stream_options: true,
    }
}

fn saved_child(
    cwd: &Path,
    route: PersistedRouteSettings,
    provider: shell::ConfigRef,
    mcp: std::collections::BTreeMap<String, shell::ConfigRef>,
    credential_refs: Vec<CredentialRef>,
) -> PersistedChildConfig {
    let mut skills = tandrio::SkillsConfig::default();
    skills.disabled.push("kept-skill".into());
    let role = shell::default_child_role();
    PersistedChildConfig {
        version: shell::AGENT_RECORD_VERSION,
        cwd: cwd.to_path_buf(),
        definition: PersistedAgentDefinition::from_prompt_profile(&PromptProfile::default()),
        policy: PersistedSessionPolicy::from_policy(&SessionPolicy::default()),
        skills,
        discovery_roots: skills::DiscoveryRoots {
            cwd: cwd.to_path_buf(),
            ..skills::DiscoveryRoots::default()
        },
        auto_compact_threshold_percent: 61,
        max_turns: 77,
        route,
        provider,
        mcp,
        credential_refs,
        role_name: role.name,
        role_instructions: role.instructions,
        effective_tool_scope: tools::ToolScope::All,
        tools_config: tools::ToolsConfig::default(),
        can_delegate: role.can_delegate,
        can_background_bash: role.can_background_bash,
        fork_turns: tools::ForkTurns::None,
        output: None,
        fork_surface_path: None,
        wait_bounds: tools::WaitBounds::default(),
        max_resident_subagents: shell::DEFAULT_MAX_RESIDENT_SUBAGENTS,
    }
}

fn write_startup_file(home: &Path, text: &str) -> PathBuf {
    let path = config_path(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, text).unwrap();
    path
}

fn startup_cli(model: &str) -> Cli {
    let mut cli = empty_cli();
    cli.model = Some(model.into());
    cli
}

fn env_snapshot_key(value: &str) -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some(value.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn subagent_config_sources() {
    let mut env_guard = EnvGuard::set(TASK6_KEY, ENV_V1).await;
    let dir = tempfile::tempdir().unwrap();
    let path = write_startup_file(dir.path(), SOURCE_FIXTURE);
    let cfg = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_eq!(cfg.api_key.as_deref(), Some(ENV_V1));
    assert_eq!(cfg.model, "env-model");
    assert_eq!(cfg.route_name, "envy");
    assert!(cfg.mcp_diagnostics.is_empty(), "{:?}", cfg.mcp_diagnostics);
    let filed = cfg
        .catalog
        .providers
        .iter()
        .find(|provider| provider.route_name == "filed")
        .unwrap();
    assert_eq!(filed.api_key.as_deref(), Some(INLINE_KEY));

    let envy = cfg
        .subagent_origins()
        .providers
        .get("envy")
        .cloned()
        .expect("envy origin");
    let filed_origin = cfg
        .subagent_origins()
        .providers
        .get("filed")
        .cloned()
        .expect("filed origin");
    let docs_ref = cfg
        .subagent_origins()
        .mcp
        .get("docs")
        .cloned()
        .expect("docs origin");
    let web_ref = cfg
        .subagent_origins()
        .mcp
        .get("web")
        .cloned()
        .expect("web origin");
    assert!(file_source(&envy.config_ref.source, &path));
    assert_eq!(envy.config_ref.selector, "provider:envy");
    assert!(is_fingerprint(&envy.config_ref.revision));
    assert!(envy.credential_refs.iter().any(|cred| matches!(
        cred,
        CredentialRef::Env { name } if name == TASK6_KEY
    )));
    assert!(file_source(&filed_origin.config_ref.source, &path));
    assert_eq!(filed_origin.config_ref.selector, "provider:filed");
    assert!(is_fingerprint(&filed_origin.config_ref.revision));
    assert!(filed_origin.credential_refs.iter().any(|cred| matches!(
        cred,
        CredentialRef::ConfigEntry { source, selector, revision }
            if file_source(source, &path)
                && selector == "provider:filed"
                && revision == &filed_origin.config_ref.revision
    )));
    assert_eq!(docs_ref.selector, "mcp:docs");
    assert_eq!(web_ref.selector, "mcp:web");
    assert!(file_source(&docs_ref.source, &path));
    assert!(file_source(&web_ref.source, &path));
    assert!(is_fingerprint(&docs_ref.revision));
    assert!(is_fingerprint(&web_ref.revision));
    let again = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_eq!(
        again
            .subagent_origins()
            .providers
            .get("envy")
            .unwrap()
            .config_ref
            .revision,
        envy.config_ref.revision
    );
    assert_eq!(
        again.subagent_origins().mcp.get("docs").unwrap().revision,
        docs_ref.revision
    );
    let origin_blob = format!("{:?}", cfg.subagent_origins());
    assert_no_secret_text("origins", &origin_blob);
    assert!(origin_blob.contains(TASK6_KEY));

    let wiring = session_wiring_from_app_config(
        &cfg,
        dir.path(),
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap();
    assert_eq!(wiring.subagent_origins(), cfg.subagent_origins());
    let resolver = wiring.child_config_resolver().expect("resolver");
    let mut docs_only = std::collections::BTreeMap::new();
    docs_only.insert("docs".into(), docs_ref.clone());
    let envy_saved = saved_child(
        dir.path(),
        saved_route("envy", "env-model", "https://envy.example/v1", 424242),
        envy.config_ref.clone(),
        docs_only,
        envy.credential_refs.clone(),
    );
    let saved_json = serde_json::to_string(&envy_saved).unwrap();
    assert_no_secret_text("persisted child", &saved_json);
    let resolved = resolver.resolve(&envy_saved).await.expect("resolve envy");
    assert_eq!(resolved.route.model_id, "env-model");
    assert_eq!(resolved.route.route_name, "envy");
    assert_eq!(resolved.route.endpoint.model, "env-model");
    assert_eq!(resolved.route.endpoint.context_window, 424242);
    assert_ne!(resolved.route.endpoint.context_window, 111111);
    assert_eq!(resolved.route.endpoint.api_key.as_deref(), Some(ENV_V1));
    assert_eq!(resolved.route.endpoint.base_url, "https://envy.example/v1");
    assert_eq!(
        resolved.route.endpoint.header_values,
        sampler::HeaderValues::Config
    );
    assert!(resolved
        .route
        .endpoint
        .headers
        .iter()
        .any(|(name, value)| name == "x-tenant" && value == HEADER_SECRET));
    assert!(resolved
        .route
        .endpoint
        .query_params
        .iter()
        .any(|(name, value)| name == "token" && value == QUERY_SECRET));
    assert_eq!(resolved.max_turns, 77);
    assert_eq!(resolved.auto_compact_threshold_percent, 61);
    assert!(resolved
        .skills
        .disabled
        .iter()
        .any(|name| name == "kept-skill"));
    assert_eq!(
        resolved.mcp_servers.keys().collect::<Vec<_>>(),
        vec!["docs"]
    );
    let docs = resolved.mcp_servers.get("docs").unwrap();
    assert_eq!(docs.command.as_deref(), Some("docs-bin"));
    assert!(docs.args.iter().any(|arg| arg == MCP_ARG));
    assert_eq!(
        docs.env.get("DOCS_TOKEN").map(String::as_str),
        Some(MCP_ENV)
    );
    assert!(docs.url.is_none());

    let filed_saved = saved_child(
        dir.path(),
        saved_route("filed", "filed-model", "https://filed.example/v1", 515151),
        filed_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        filed_origin.credential_refs.clone(),
    );
    let filed_resolved = resolver.resolve(&filed_saved).await.expect("resolve filed");
    assert_eq!(filed_resolved.route.model_id, "filed-model");
    assert_eq!(filed_resolved.route.endpoint.context_window, 515151);
    assert_ne!(filed_resolved.route.endpoint.context_window, 333333);
    assert_eq!(
        filed_resolved.route.endpoint.api_key.as_deref(),
        Some(INLINE_KEY)
    );
    assert_ne!(
        filed_resolved.route.endpoint.api_key.as_deref(),
        Some(ENV_V1)
    );

    let mut both = std::collections::BTreeMap::new();
    both.insert("docs".into(), docs_ref.clone());
    both.insert("web".into(), web_ref.clone());
    let both_saved = saved_child(
        dir.path(),
        saved_route("envy", "env-model", "https://envy.example/v1", 424242),
        envy.config_ref.clone(),
        both,
        envy.credential_refs.clone(),
    );
    let both_resolved = resolver
        .resolve(&both_saved)
        .await
        .expect("resolve both mcp");
    let web = both_resolved.mcp_servers.get("web").unwrap();
    assert!(web.url.as_deref().unwrap().contains(MCP_URL_SECRET));
    assert_eq!(
        web.headers.get("Authorization").map(String::as_str),
        Some(&format!("Bearer {MCP_HEADER}")[..])
    );
    assert_eq!(
        both_resolved
            .mcp_servers
            .get("docs")
            .unwrap()
            .command
            .as_deref(),
        Some("docs-bin")
    );

    env_guard.put(TASK6_KEY, ENV_V2);
    let rotated = resolver.resolve(&envy_saved).await.expect("rotated env");
    assert_eq!(rotated.route.endpoint.api_key.as_deref(), Some(ENV_V2));
    assert_eq!(rotated.route.endpoint.context_window, 424242);
    let rotated_load = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_eq!(
        rotated_load
            .subagent_origins()
            .providers
            .get("envy")
            .unwrap()
            .config_ref
            .revision,
        envy.config_ref.revision
    );

    env_guard.unset(TASK6_KEY);
    let missing = resolver.resolve(&envy_saved).await.unwrap_err();
    assert_eq!(missing, ReloadConfigError::CredentialMissing);
    assert_eq!(missing.to_string(), "credential_missing");
    assert_no_secret_text("credential error", &missing.to_string());

    env_guard.put(TASK6_KEY, ENV_V1);
    let spaced = SOURCE_FIXTURE.replace(
        "base_url = \"https://envy.example/v1\"",
        "base_url  =  \"https://envy.example/v1\"",
    );
    std::fs::write(&path, &spaced).unwrap();
    let spaced_load = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_ne!(
        spaced_load
            .subagent_origins()
            .providers
            .get("envy")
            .unwrap()
            .config_ref
            .revision,
        envy.config_ref.revision
    );
    assert_eq!(
        spaced_load
            .subagent_origins()
            .providers
            .get("filed")
            .unwrap()
            .config_ref
            .revision,
        filed_origin.config_ref.revision
    );
    assert_eq!(
        spaced_load
            .subagent_origins()
            .mcp
            .get("docs")
            .unwrap()
            .revision,
        docs_ref.revision
    );
    assert_eq!(
        spaced_load
            .subagent_origins()
            .mcp
            .get("web")
            .unwrap()
            .revision,
        web_ref.revision
    );
    let model_only = SOURCE_FIXTURE.replace("context_window = 111111", "context_window = 111112");
    std::fs::write(&path, &model_only).unwrap();
    let model_load = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_ne!(
        model_load
            .subagent_origins()
            .providers
            .get("envy")
            .unwrap()
            .config_ref
            .revision,
        envy.config_ref.revision
    );
    assert_eq!(
        model_load
            .subagent_origins()
            .providers
            .get("filed")
            .unwrap()
            .config_ref
            .revision,
        filed_origin.config_ref.revision
    );
    assert_eq!(
        model_load
            .subagent_origins()
            .mcp
            .get("docs")
            .unwrap()
            .revision,
        docs_ref.revision
    );
    let rewritten = SOURCE_FIXTURE.replace("https://envy.example/v1", "https://envy.example/v2");
    std::fs::write(&path, rewritten).unwrap();
    let changed = resolver.resolve(&envy_saved).await.unwrap_err();
    assert_eq!(changed, ReloadConfigError::ConfigChanged);
    assert_eq!(changed.to_string(), "config_changed");
    assert_no_secret_text("changed error", &changed.to_string());
    let changed_load = load_startup_config(&source_cli(), &blank_env(), Some(dir.path())).unwrap();
    assert_ne!(
        changed_load
            .subagent_origins()
            .providers
            .get("envy")
            .unwrap()
            .config_ref
            .revision,
        envy.config_ref.revision
    );
    assert_eq!(
        changed_load
            .subagent_origins()
            .providers
            .get("filed")
            .unwrap()
            .config_ref
            .revision,
        filed_origin.config_ref.revision
    );
    assert_eq!(
        changed_load
            .subagent_origins()
            .mcp
            .get("docs")
            .unwrap()
            .revision,
        docs_ref.revision
    );
    assert_eq!(
        changed_load
            .subagent_origins()
            .mcp
            .get("web")
            .unwrap()
            .revision,
        web_ref.revision
    );

    std::fs::remove_file(&path).unwrap();
    let gone = resolver.resolve(&envy_saved).await.unwrap_err();
    assert_eq!(gone, ReloadConfigError::SourceMissing);
    assert_eq!(gone.to_string(), "source_missing");

    let mut cli = empty_cli();
    cli.base_url = Some("https://cli.example/v1".into());
    cli.model = Some("cli-only-model".into());
    let ephemeral = load_startup_config(&cli, &key_env(), None).unwrap();
    assert_eq!(ephemeral.route_name, "default");
    assert_eq!(ephemeral.model, "cli-only-model");
    let ephemeral_origin = ephemeral
        .subagent_origins()
        .providers
        .get("default")
        .cloned()
        .expect("ephemeral origin");
    assert!(matches!(
        ephemeral_origin.config_ref.source,
        ConfigSourceRef::Ephemeral
    ));
    assert_no_secret_text(
        "ephemeral origins",
        &format!("{:?}", ephemeral.subagent_origins()),
    );
    let ephemeral_saved = saved_child(
        dir.path(),
        saved_route(
            "default",
            "cli-only-model",
            "https://cli.example/v1",
            424242,
        ),
        ephemeral_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        ephemeral_origin.credential_refs.clone(),
    );
    let ephemeral_wiring = session_wiring_from_app_config(
        &ephemeral,
        dir.path(),
        ProviderScope::new(
            ephemeral.api,
            ephemeral.route_name.clone(),
            ephemeral.model.clone(),
        ),
    )
    .unwrap();
    let ephemeral_resolver = ephemeral_wiring
        .child_config_resolver()
        .expect("ephemeral resolver");
    let ephemeral_err = ephemeral_resolver
        .resolve(&ephemeral_saved)
        .await
        .unwrap_err();
    assert_eq!(ephemeral_err, ReloadConfigError::EphemeralConfig);
    assert_eq!(ephemeral_err.to_string(), "ephemeral_config");
    let missing_home = tempfile::tempdir().unwrap();
    let missing = load_startup_config(&cli, &key_env(), Some(missing_home.path())).unwrap();
    assert!(matches!(
        missing
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .config_ref
            .source,
        ConfigSourceRef::Ephemeral
    ));

    env_guard.put("TANDRIO_TASK6_HEADER", "hdr-secret-v1");
    let top_home = tempfile::tempdir().unwrap();
    let top_text = r#"
api = "chat_completions"
base_url = "https://top.example/v1"
api_key = "sk-test-secret"
model = "top-model"
headers = { "x-env" = "$TANDRIO_TASK6_HEADER" }
"#;
    let top_path = write_startup_file(top_home.path(), top_text);
    let top = load_startup_config(&empty_cli(), &blank_env(), Some(top_home.path())).unwrap();
    assert_eq!(top.route_name, "default");
    assert_eq!(top.model, "top-model");
    assert_eq!(top.api_key.as_deref(), Some("sk-test-secret"));
    let top_origin = top
        .subagent_origins()
        .providers
        .get("default")
        .cloned()
        .expect("default origin");
    assert!(file_source(&top_origin.config_ref.source, &top_path));
    assert_eq!(top_origin.config_ref.selector, "provider:default");
    assert!(is_fingerprint(&top_origin.config_ref.revision));
    assert_ne!(top_origin.config_ref.revision, definition_fingerprint(""));
    assert!(top_origin.credential_refs.iter().any(|cred| matches!(
        cred,
        CredentialRef::ConfigEntry { source, selector, revision }
            if file_source(source, &top_path)
                && selector == "provider:default"
                && revision == &top_origin.config_ref.revision
    )));
    assert!(!top_origin
        .credential_refs
        .iter()
        .any(|cred| matches!(cred, CredentialRef::Unavailable)));
    let top_blob = format!("{:?}", top.subagent_origins());
    assert_no_secret_text("top origins", &top_blob);
    assert_no_secret_text("top revision", &top_origin.config_ref.revision);
    let top_wiring = session_wiring_from_app_config(
        &top,
        top_home.path(),
        ProviderScope::new(top.api, top.route_name.clone(), top.model.clone()),
    )
    .unwrap();
    assert_eq!(top_wiring.subagent_origins(), top.subagent_origins());
    let top_resolver = top_wiring.child_config_resolver().expect("top resolver");
    let top_saved = saved_child(
        top_home.path(),
        saved_route("default", "top-model", "https://top.example/v1", 424242),
        top_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        top_origin.credential_refs.clone(),
    );
    let top_json = serde_json::to_string(&top_saved).unwrap();
    assert_no_secret_text("top child", &top_json);
    assert_no_secret_text("top child revision", &top_saved.provider.revision);
    let top_resolved = top_resolver.resolve(&top_saved).await.expect("resolve top");
    assert_eq!(
        top_resolved.route.endpoint.api_key.as_deref(),
        Some("sk-test-secret")
    );
    assert_eq!(
        top_resolved.route.endpoint.header_values,
        sampler::HeaderValues::Config
    );
    assert!(top_resolved
        .route
        .endpoint
        .headers
        .iter()
        .any(|(name, value)| name == "x-env" && value == "$TANDRIO_TASK6_HEADER"));
    let resolved_v1 = sampler::resolve_request_headers(
        &top_resolved.route.endpoint.headers,
        top_resolved.route.endpoint.header_values,
    )
    .await;
    assert!(resolved_v1
        .pairs
        .iter()
        .any(|(name, value)| name == "x-env" && value == "hdr-secret-v1"));
    env_guard.put("TANDRIO_TASK6_HEADER", "hdr-secret-v2");
    let top_rotated = top_resolver
        .resolve(&top_saved)
        .await
        .expect("rotated header");
    assert_eq!(
        top_rotated.route.endpoint.header_values,
        sampler::HeaderValues::Config
    );
    assert!(top_rotated
        .route
        .endpoint
        .headers
        .iter()
        .any(|(name, value)| name == "x-env" && value == "$TANDRIO_TASK6_HEADER"));
    let resolved_v2 = sampler::resolve_request_headers(
        &top_rotated.route.endpoint.headers,
        top_rotated.route.endpoint.header_values,
    )
    .await;
    assert!(resolved_v2
        .pairs
        .iter()
        .any(|(name, value)| name == "x-env" && value == "hdr-secret-v2"));
    let top_again = load_startup_config(&empty_cli(), &blank_env(), Some(top_home.path())).unwrap();
    assert_eq!(
        top_again
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .config_ref
            .revision,
        top_origin.config_ref.revision
    );
    env_guard.unset("TANDRIO_TASK6_HEADER");
    let top_unset = top_resolver
        .resolve(&top_saved)
        .await
        .expect("unset header env omits header at request boundary");
    let resolved_unset = sampler::resolve_request_headers(
        &top_unset.route.endpoint.headers,
        top_unset.route.endpoint.header_values,
    )
    .await;
    assert!(!resolved_unset.pairs.iter().any(|(name, _)| name == "x-env"));
    env_guard.put("TANDRIO_TASK6_HEADER", "hdr-secret-v1");
    let top_model = top_text.replace("model = \"top-model\"", "model = \"top-model-2\"");
    std::fs::write(&top_path, top_model).unwrap();
    let top_changed =
        load_startup_config(&empty_cli(), &blank_env(), Some(top_home.path())).unwrap();
    assert_ne!(
        top_changed
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .config_ref
            .revision,
        top_origin.config_ref.revision
    );
    assert_eq!(
        top_resolver.resolve(&top_saved).await.unwrap_err(),
        ReloadConfigError::ConfigChanged
    );

    env_guard.put("TANDRIO_API_KEY", "sk-test-secret");
    let env_home = tempfile::tempdir().unwrap();
    let env_text = r#"
base_url = "https://envdefault.example/v1"
model = "envkey-model"
"#;
    let env_path = write_startup_file(env_home.path(), env_text);
    let env_cfg = load_startup_config(
        &empty_cli(),
        &env_snapshot_key("sk-test-secret"),
        Some(env_home.path()),
    )
    .unwrap();
    assert_eq!(env_cfg.api_key.as_deref(), Some("sk-test-secret"));
    let env_origin = env_cfg
        .subagent_origins()
        .providers
        .get("default")
        .cloned()
        .expect("env default");
    assert!(file_source(&env_origin.config_ref.source, &env_path));
    assert_ne!(env_origin.config_ref.revision, definition_fingerprint(""));
    assert_eq!(
        env_origin.credential_refs,
        vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".into(),
        }]
    );
    assert_no_secret_text("env origins", &format!("{:?}", env_cfg.subagent_origins()));
    assert_no_secret_text("env revision", &env_origin.config_ref.revision);
    let env_wiring = session_wiring_from_app_config(
        &env_cfg,
        env_home.path(),
        ProviderScope::new(
            env_cfg.api,
            env_cfg.route_name.clone(),
            env_cfg.model.clone(),
        ),
    )
    .unwrap();
    assert_eq!(env_wiring.subagent_origins(), env_cfg.subagent_origins());
    let env_saved = saved_child(
        env_home.path(),
        saved_route(
            "default",
            "envkey-model",
            "https://envdefault.example/v1",
            424242,
        ),
        env_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        env_origin.credential_refs.clone(),
    );
    assert_no_secret_text("env child", &serde_json::to_string(&env_saved).unwrap());
    let env_resolver = env_wiring.child_config_resolver().expect("env resolver");
    let env_resolved = env_resolver.resolve(&env_saved).await.expect("resolve env");
    assert_eq!(
        env_resolved.route.endpoint.api_key.as_deref(),
        Some("sk-test-secret")
    );
    env_guard.put("TANDRIO_API_KEY", "rotated-env-key");
    let env_rotated = env_resolver.resolve(&env_saved).await.expect("rotate env");
    assert_eq!(
        env_rotated.route.endpoint.api_key.as_deref(),
        Some("rotated-env-key")
    );
    let env_again = load_startup_config(
        &empty_cli(),
        &env_snapshot_key("sk-test-secret"),
        Some(env_home.path()),
    )
    .unwrap();
    assert_eq!(
        env_again
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .config_ref
            .revision,
        env_origin.config_ref.revision
    );
    env_guard.unset("TANDRIO_API_KEY");
    assert_eq!(
        env_resolver.resolve(&env_saved).await.unwrap_err(),
        ReloadConfigError::CredentialMissing
    );
    env_guard.put("TANDRIO_API_KEY", "sk-test-secret");

    let both_home = tempfile::tempdir().unwrap();
    let both_text = r#"
base_url = "https://both.example/v1"
api_key = "file-key-not-used"
model = "both-model"
"#;
    let both_path = write_startup_file(both_home.path(), both_text);
    let both_cfg = load_startup_config(
        &empty_cli(),
        &env_snapshot_key("sk-test-secret"),
        Some(both_home.path()),
    )
    .unwrap();
    assert_eq!(both_cfg.api_key.as_deref(), Some("sk-test-secret"));
    let both_origin = both_cfg
        .subagent_origins()
        .providers
        .get("default")
        .cloned()
        .expect("both origin");
    assert!(file_source(&both_origin.config_ref.source, &both_path));
    assert_eq!(
        both_origin.credential_refs,
        vec![CredentialRef::Env {
            name: "TANDRIO_API_KEY".into(),
        }]
    );
    assert_no_secret_text(
        "both origins",
        &format!("{:?}", both_cfg.subagent_origins()),
    );
    assert_no_secret_text("both revision", &both_origin.config_ref.revision);
    let both_wiring = session_wiring_from_app_config(
        &both_cfg,
        both_home.path(),
        ProviderScope::new(
            both_cfg.api,
            both_cfg.route_name.clone(),
            both_cfg.model.clone(),
        ),
    )
    .unwrap();
    assert_eq!(both_wiring.subagent_origins(), both_cfg.subagent_origins());
    let both_saved = saved_child(
        both_home.path(),
        saved_route("default", "both-model", "https://both.example/v1", 424242),
        both_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        both_origin.credential_refs.clone(),
    );
    assert_no_secret_text("both child", &serde_json::to_string(&both_saved).unwrap());
    let both_resolved = both_wiring
        .child_config_resolver()
        .expect("both resolver")
        .resolve(&both_saved)
        .await
        .expect("resolve both");
    assert_eq!(
        both_resolved.route.endpoint.api_key.as_deref(),
        Some("sk-test-secret")
    );
    assert_ne!(
        both_resolved.route.endpoint.api_key.as_deref(),
        Some("file-key-not-used")
    );

    let open_home = tempfile::tempdir().unwrap();
    let open_text = r#"
[[providers]]
id = "open"
api = "chat_completions"
base_url = "https://open.example/v1"
auth = "none"

[[providers.models]]
id = "open-model"
"#;
    let open_path = write_startup_file(open_home.path(), open_text);
    let open_cfg = load_startup_config(
        &startup_cli("open/open-model"),
        &blank_env(),
        Some(open_home.path()),
    )
    .unwrap();
    assert_eq!(open_cfg.route_name, "open");
    assert!(open_cfg.api_key.is_none());
    let open_origin = open_cfg
        .subagent_origins()
        .providers
        .get("open")
        .cloned()
        .expect("open origin");
    assert!(file_source(&open_origin.config_ref.source, &open_path));
    assert!(open_origin.credential_refs.is_empty());
    assert_ne!(open_origin.config_ref.revision, definition_fingerprint(""));
    let mut open_route = saved_route("open", "open-model", "https://open.example/v1", 424242);
    open_route.auth_scheme = AuthScheme::None;
    let open_saved = saved_child(
        open_home.path(),
        open_route,
        open_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        open_origin.credential_refs.clone(),
    );
    let open_wiring = session_wiring_from_app_config(
        &open_cfg,
        open_home.path(),
        ProviderScope::new(
            open_cfg.api,
            open_cfg.route_name.clone(),
            open_cfg.model.clone(),
        ),
    )
    .unwrap();
    assert_eq!(open_wiring.subagent_origins(), open_cfg.subagent_origins());
    let open_resolved = open_wiring
        .child_config_resolver()
        .expect("open resolver")
        .resolve(&open_saved)
        .await
        .expect("resolve open");
    assert!(open_resolved.route.endpoint.api_key.is_none());
    assert_eq!(open_resolved.route.endpoint.auth_scheme, AuthScheme::None);

    let inline_home = tempfile::tempdir().unwrap();
    let inline_text = r#"
providers = [
  { id = "inline", api = "chat_completions", base_url = "https://inline.example/v1", api_key = "sk-test-secret", models = [ { id = "inline-model" } ] }
]
"#;
    let inline_path = write_startup_file(inline_home.path(), inline_text);
    let inline_cfg = load_startup_config(
        &startup_cli("inline/inline-model"),
        &blank_env(),
        Some(inline_home.path()),
    )
    .unwrap();
    let inline_origin = inline_cfg
        .subagent_origins()
        .providers
        .get("inline")
        .cloned()
        .expect("inline origin");
    assert!(file_source(&inline_origin.config_ref.source, &inline_path));
    assert!(inline_origin.credential_refs.iter().any(|cred| matches!(
        cred,
        CredentialRef::ConfigEntry { source, selector, revision }
            if file_source(source, &inline_path)
                && selector == "provider:inline"
                && revision == &inline_origin.config_ref.revision
    )));
    assert_no_secret_text(
        "inline origins",
        &format!("{:?}", inline_cfg.subagent_origins()),
    );
    assert_no_secret_text("inline revision", &inline_origin.config_ref.revision);
    let inline_wiring = session_wiring_from_app_config(
        &inline_cfg,
        inline_home.path(),
        ProviderScope::new(
            inline_cfg.api,
            inline_cfg.route_name.clone(),
            inline_cfg.model.clone(),
        ),
    )
    .unwrap();
    assert_eq!(
        inline_wiring.subagent_origins(),
        inline_cfg.subagent_origins()
    );
    let inline_saved = saved_child(
        inline_home.path(),
        saved_route(
            "inline",
            "inline-model",
            "https://inline.example/v1",
            424242,
        ),
        inline_origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        inline_origin.credential_refs.clone(),
    );
    assert_no_secret_text(
        "inline child",
        &serde_json::to_string(&inline_saved).unwrap(),
    );
    let inline_resolver = inline_wiring
        .child_config_resolver()
        .expect("inline resolver");
    let inline_resolved = inline_resolver
        .resolve(&inline_saved)
        .await
        .expect("resolve inline");
    assert_eq!(
        inline_resolved.route.endpoint.api_key.as_deref(),
        Some("sk-test-secret")
    );
    let inline_spaced = inline_text.replace(
        "base_url = \"https://inline.example/v1\"",
        "base_url  =  \"https://inline.example/v1\"",
    );
    std::fs::write(&inline_path, &inline_spaced).unwrap();
    let inline_spaced_cfg = load_startup_config(
        &startup_cli("inline/inline-model"),
        &blank_env(),
        Some(inline_home.path()),
    )
    .unwrap();
    assert_ne!(
        inline_spaced_cfg
            .subagent_origins()
            .providers
            .get("inline")
            .unwrap()
            .config_ref
            .revision,
        inline_origin.config_ref.revision
    );
    let inline_changed =
        inline_text.replace("https://inline.example/v1", "https://inline.example/v2");
    std::fs::write(&inline_path, inline_changed).unwrap();
    let inline_changed_cfg = load_startup_config(
        &startup_cli("inline/inline-model"),
        &blank_env(),
        Some(inline_home.path()),
    )
    .unwrap();
    assert_ne!(
        inline_changed_cfg
            .subagent_origins()
            .providers
            .get("inline")
            .unwrap()
            .config_ref
            .revision,
        inline_origin.config_ref.revision
    );
    assert_eq!(
        inline_resolver.resolve(&inline_saved).await.unwrap_err(),
        ReloadConfigError::ConfigChanged
    );
}

#[tokio::test]
async fn process_base_url_override_is_not_reloadable() {
    let home = tempfile::tempdir().unwrap();
    let text = r#"
base_url = "https://file-a.example/v1"
api_key = "file-key"
model = "override-model"

[[providers]]
id = "kept"
api = "chat_completions"
base_url = "https://kept.example/v1"
api_key = "file-key"

[[providers.models]]
id = "kept-model"
"#;
    let path = write_startup_file(home.path(), text);
    let mut cli = empty_cli();
    cli.model = Some("override-model".into());
    cli.base_url = Some("https://process-b.example/v1".into());
    let cfg = load_startup_config(&cli, &blank_env(), Some(home.path())).unwrap();
    assert_eq!(cfg.base_url, "https://process-b.example/v1");
    let origin = cfg
        .subagent_origins()
        .providers
        .get("default")
        .expect("default origin");
    assert!(matches!(
        origin.config_ref.source,
        ConfigSourceRef::Ephemeral
    ));
    assert!(file_source(
        &cfg.subagent_origins()
            .providers
            .get("kept")
            .expect("named provider")
            .config_ref
            .source,
        &path
    ));
    let saved = saved_child(
        home.path(),
        saved_route(
            "default",
            "override-model",
            "https://process-b.example/v1",
            32_000,
        ),
        origin.config_ref.clone(),
        std::collections::BTreeMap::new(),
        origin.credential_refs.clone(),
    );
    let mut cleared_cli = empty_cli();
    cleared_cli.model = Some("override-model".into());
    let cleared = load_startup_config(&cleared_cli, &blank_env(), Some(home.path())).unwrap();
    assert_eq!(cleared.base_url, "https://file-a.example/v1");
    let err = cleared
        .child_config_resolver()
        .resolve(&saved)
        .await
        .expect_err("override is not reloadable");
    assert_eq!(err, ReloadConfigError::EphemeralConfig);

    let mut same = empty_cli();
    same.model = Some("override-model".into());
    same.base_url = Some("https://file-a.example/v1".into());
    let matched = load_startup_config(&same, &blank_env(), Some(home.path())).unwrap();
    assert_eq!(matched.base_url, "https://file-a.example/v1");
    assert!(matches!(
        matched
            .subagent_origins()
            .providers
            .get("default")
            .expect("matched default")
            .config_ref
            .source,
        ConfigSourceRef::Ephemeral
    ));
    let matched_saved = saved_child(
        home.path(),
        saved_route(
            "default",
            "override-model",
            "https://file-a.example/v1",
            32_000,
        ),
        matched
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .config_ref
            .clone(),
        std::collections::BTreeMap::new(),
        matched
            .subagent_origins()
            .providers
            .get("default")
            .unwrap()
            .credential_refs
            .clone(),
    );
    let matched_err = cleared
        .child_config_resolver()
        .resolve(&matched_saved)
        .await
        .expect_err("matching override is still ephemeral");
    assert_eq!(matched_err, ReloadConfigError::EphemeralConfig);
}

#[tokio::test]
async fn reload_mcp_keeps_inline_tables_and_absolute_cwd() {
    let home = tempfile::tempdir().unwrap();
    let text = r#"
base_url = "https://file-a.example/v1"
api_key = "file-key"
model = "mcp-model"

[mcp_servers]
docs = { command = "docs-bin", args = ["--stdio"], cwd = "rel" }

[mcp_servers.tabled]
command = "docs-bin"
args = ["--stdio"]
cwd = "rel"
"#;
    let path = write_startup_file(home.path(), text);
    let mut cli = empty_cli();
    cli.model = Some("mcp-model".into());
    let cfg = load_startup_config(&cli, &blank_env(), Some(home.path())).unwrap();
    let expected_cwd = path.parent().unwrap().join("rel");
    for name in ["docs", "tabled"] {
        let server = cfg
            .mcp_servers
            .get(name)
            .unwrap_or_else(|| panic!("{name}"));
        assert_eq!(server.command.as_deref(), Some("docs-bin"));
        assert_eq!(server.args, vec!["--stdio".to_string()]);
        assert_eq!(server.cwd.as_deref(), Some(expected_cwd.as_path()));
    }
    let mut mcp = std::collections::BTreeMap::new();
    mcp.insert(
        "docs".into(),
        cfg.subagent_origins().mcp.get("docs").unwrap().clone(),
    );
    mcp.insert(
        "tabled".into(),
        cfg.subagent_origins().mcp.get("tabled").unwrap().clone(),
    );
    let origin = cfg
        .subagent_origins()
        .providers
        .get("default")
        .expect("default");
    let saved = saved_child(
        home.path(),
        saved_route("default", "mcp-model", cfg.base_url.as_str(), 32_000),
        origin.config_ref.clone(),
        mcp,
        origin.credential_refs.clone(),
    );
    let resolved = cfg
        .child_config_resolver()
        .resolve(&saved)
        .await
        .expect("reload mcp");
    for name in ["docs", "tabled"] {
        let server = resolved
            .mcp_servers
            .get(name)
            .unwrap_or_else(|| panic!("reloaded {name}"));
        assert_eq!(server.command.as_deref(), Some("docs-bin"));
        assert_eq!(server.args, vec!["--stdio".to_string()]);
        assert_eq!(server.cwd.as_deref(), Some(expected_cwd.as_path()));
    }
}

#[tokio::test]
async fn reload_mcp_keeps_an_outer_inline_table() {
    let home = tempfile::tempdir().unwrap();
    let text = r#"
base_url = "https://file-a.example/v1"
api_key = "file-key"
model = "mcp-model"
mcp_servers = { docs = { command = "docs-bin", args = ["--stdio"], cwd = "rel" } }
"#;
    let path = write_startup_file(home.path(), text);
    let mut cli = empty_cli();
    cli.model = Some("mcp-model".into());
    let cfg = load_startup_config(&cli, &blank_env(), Some(home.path())).unwrap();
    let server = cfg.mcp_servers.get("docs").expect("docs loaded");
    assert_eq!(server.command.as_deref(), Some("docs-bin"));
    let origin = cfg.subagent_origins().mcp.get("docs").expect("docs origin");
    assert!(
        file_source(&origin.source, &path),
        "outer inline mcp was marked ephemeral: {origin:?}"
    );
    let provider = cfg
        .subagent_origins()
        .providers
        .get("default")
        .expect("default");
    let mut mcp = std::collections::BTreeMap::new();
    mcp.insert("docs".into(), origin.clone());
    let saved = saved_child(
        home.path(),
        saved_route("default", "mcp-model", cfg.base_url.as_str(), 32_000),
        provider.config_ref.clone(),
        mcp,
        provider.credential_refs.clone(),
    );
    let resolved = cfg
        .child_config_resolver()
        .resolve(&saved)
        .await
        .expect("reload outer inline mcp");
    let reloaded = resolved.mcp_servers.get("docs").expect("reloaded docs");
    assert_eq!(reloaded.command.as_deref(), Some("docs-bin"));
    assert_eq!(reloaded.args, vec!["--stdio".to_string()]);
    assert_eq!(
        reloaded.cwd.as_deref(),
        Some(path.parent().unwrap().join("rel").as_path())
    );
}

#[test]
fn config_rejects_invalid_wait_bounds_and_allows_zero_max_resident_with_custom_roles() {
    let valid_toml = r#"
api_key = "test-key"

[subagents]
max_resident = 0
wait_min_ms = 5000
wait_default_ms = 15000
wait_max_ms = 120000

[subagents.roles.code_reviewer]
description = "Code review specialist"
instructions = "Inspect diffs without modifying files."
allowed_tools = ["read_file", "grep"]
can_delegate = false
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(valid_toml)).unwrap();
    assert_eq!(cfg.max_resident_subagents, 0);
    assert_eq!(
        cfg.wait_bounds,
        tools::WaitBounds {
            min_ms: 5_000,
            default_ms: 15_000,
            max_ms: 120_000,
        }
    );
    let code_reviewer = cfg
        .role_catalog
        .get("code_reviewer")
        .expect("custom code_reviewer role");
    assert_eq!(code_reviewer.description, "Code review specialist");
    assert_eq!(
        code_reviewer.instructions,
        "Inspect diffs without modifying files."
    );
    assert_eq!(
        code_reviewer.allowed_tools.as_deref(),
        Some(["read_file", "grep"].map(str::to_string).as_slice())
    );
    assert!(!code_reviewer.can_delegate);
    assert!(!code_reviewer.can_background_bash);
    assert!(cfg.role_catalog.get("default").is_some());
    assert!(cfg.role_catalog.get("explorer").is_some());
    assert!(cfg.role_catalog.get("reviewer").is_some());
    assert!(cfg.role_catalog.get("worker").is_none());

    for invalid_subagents in [
        "wait_min_ms = 0",
        "wait_min_ms = 20000\nwait_default_ms = 10000",
        "wait_default_ms = 4000000\nwait_max_ms = 3600000",
    ] {
        let bad = format!("api_key = \"test-key\"\n\n[subagents]\n{invalid_subagents}\n");
        let err = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&bad)).unwrap_err();
        assert!(
            matches!(err, ConfigError::BadSubagentConfig(_)),
            "expected BadSubagentConfig for {invalid_subagents}, got {err:?}"
        );
    }
}

#[test]
fn regression_role_toml_preserves_schema_numbers() {
    let config = r#"
api_key = "test-key"
[subagents.roles.sample.output]
type = "number"
allOf = [{ minimum = +1.000_000_000_000_000_1 }]
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(config)).unwrap();
    let schema = cfg
        .role_catalog
        .get("sample")
        .unwrap()
        .output
        .as_ref()
        .unwrap();
    assert!(agent::validate_role_output_json(schema, "1").is_err());
    assert!(agent::validate_role_output_json(schema, "1.0000000000000001").is_ok());
}

#[test]
fn subagents_config_validates_roles_thinking_levels_and_wires_session() {
    let default_cfg = empty_cfg();
    assert_eq!(default_cfg.max_resident_subagents, 6);
    assert_eq!(default_cfg.wait_bounds, tools::WaitBounds::DEFAULT);
    assert_eq!(default_cfg.role_catalog.roles().len(), 3);

    let custom_toml = r#"
api_key = "test-key"

[subagents]
max_resident = 2
wait_min_ms = 2000
wait_default_ms = 10000
wait_max_ms = 60000

[subagents.roles.auditor]
description = "Security auditor"
instructions = "Check invariants."
allowed_tools = ["read_file", "bash"]
default_model = "gpt-5"
default_reasoning_effort = "high"
can_delegate = true

[subagents.roles.fg_runner]
allowed_tools = ["bash"]
can_background_bash = false

[subagents.roles.open_worker]
description = "Unrestricted tools"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(custom_toml)).unwrap();
    assert_eq!(cfg.max_resident_subagents, 2);
    assert_eq!(
        cfg.wait_bounds,
        tools::WaitBounds {
            min_ms: 2_000,
            default_ms: 10_000,
            max_ms: 60_000,
        }
    );
    let auditor = cfg.role_catalog.get("auditor").unwrap();
    assert_eq!(auditor.default_model.as_deref(), Some("gpt-5"));
    assert_eq!(
        auditor.default_reasoning_effort,
        Some(protocol::ThinkingLevel::High)
    );
    assert!(auditor.can_delegate);
    assert!(
        auditor.can_background_bash,
        "omitted can_background_bash defaults to true when bash is allowed"
    );

    let fg = cfg.role_catalog.get("fg_runner").unwrap();
    assert!(!fg.can_background_bash);

    let open = cfg.role_catalog.get("open_worker").unwrap();
    assert!(open.allowed_tools.is_none());
    assert!(open.can_background_bash);

    let cwd = tempfile::tempdir().unwrap();
    let wiring = session_wiring_from_app_config(
        &cfg,
        cwd.path(),
        ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
    )
    .unwrap();
    assert_eq!(wiring.subagents().max_resident_subagents, 2);
    assert_eq!(wiring.subagents().wait_bounds, cfg.wait_bounds);
    assert!(wiring.subagents().role_catalog.get("auditor").is_some());

    for invalid_role in [
        "[subagents.roles.\"\"]\ndescription = \"empty\"",
        "[subagents.roles.\" padded \"]\ndescription = \"ws\"",
        "[subagents.roles.default]\ndescription = \"duplicate builtin default\"",
        "[subagents.roles.explorer]\ndescription = \"duplicate builtin explorer\"",
        "[subagents.roles.reviewer]\ndescription = \"duplicate builtin reviewer\"",
        "[subagents.roles.bad_effort]\ndefault_reasoning_effort = \"x-high\"",
        "[subagents.roles.bad_fork]\nfork_turns = \"some\"",
        "[subagents.roles.shorthand_output]\noutput = { summary = \"string\" }",
        "[subagents.roles.bad_output_type]\noutput = { type = \"unknown\" }",
        "[subagents.roles.bad_output_nested]\noutput = { properties = { summary = \"string\" } }",
        "[subagents.roles.bad_output_enum]\noutput = { enum = \"pass\" }",
        "[subagents.roles.padded_name]\nname = \" padded_name \"\ndescription = \"padded explicit name\"",
    ] {
        let toml = format!("api_key = \"test-key\"\n\n{invalid_role}\n");
        let err = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&toml)).unwrap_err();
        assert!(
            matches!(err, ConfigError::BadSubagentConfig(_)),
            "expected BadSubagentConfig for {invalid_role}, got {err:?}"
        );
    }

    for unknown_key_toml in [
        "api_key = \"test-key\"\n\n[subagents]\nunknown_setting = 1\n",
        "api_key = \"test-key\"\n\n[subagents.roles.reviewer]\ndescription = \"ok\"\nunknown_role_field = true\n",
        "api_key = \"test-key\"\n\n[subagents.roles.reviewer]\ndescription = \"ok\"\ncolor = \"mint\"\n",
    ] {
        let err = load_config(&empty_cli(), &EnvSnapshot::default(), Some(unknown_key_toml))
            .unwrap_err();
        assert!(
            err.to_string().contains("unknown field"),
            "expected unknown field error for {unknown_key_toml:?}, got {err:?}"
        );
    }

    let extended_toml = r#"
api_key = "test-key"

[subagents.roles.custom_full]
description = "Extended fields"
tools = ["read_file", "mcp__github__list_issues"]
disallowed_tools = ["bash", "mcp__fs__unlink"]
model = "inherit"
max_turns = 12
prompt_mode = "full"
fork_turns = "none"

[subagents.roles.custom_full.output]
type = "object"
required = ["summary", "verdict", "score"]
additionalProperties = false

[subagents.roles.custom_full.output.properties]
summary = { type = "string" }
verdict = { enum = ["pass", "fail"] }
score = { type = "number", minimum = 0, maximum = 1 }
ok = { type = "boolean" }
"#;
    let ext_cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(extended_toml)).unwrap();
    let role = ext_cfg.role_catalog.get("custom_full").unwrap();
    assert_eq!(
        role.allowed_tools,
        Some(vec!["read_file".into(), "github__list_issues".into()])
    );
    assert_eq!(
        role.disallowed_tools,
        std::collections::BTreeSet::from(["bash".into(), "fs__unlink".into()])
    );
    assert_eq!(role.default_model, None);
    assert_eq!(role.max_turns, Some(12));
    assert_eq!(role.prompt_mode, Some(agent::PromptMode::Full));
    assert_eq!(role.fork_turns, Some(tools::ForkTurns::None));
    let output = role.output.as_ref().unwrap();
    assert!(agent::validate_role_output_json(
        output,
        r#"{"summary":"Looks good","verdict":"pass","score":0.75}"#
    )
    .is_ok());
    assert!(agent::validate_role_output_json(
        output,
        r#"{"summary":"Looks good","verdict":"pass","score":2}"#
    )
    .is_err());
    assert!(agent::validate_role_output_json(
        output,
        r#"{"summary":"Looks good","verdict":"pass","score":0.75,"extra":true}"#
    )
    .is_err());
}

#[test]
fn tools_config_table_parses_modes_eager_and_rejects_invalid_entries() {
    let default_cfg = empty_cfg();
    assert_eq!(default_cfg.tools, tools::ToolsConfig::default());
    assert_eq!(default_cfg.tools.mode, tools::ToolsLoadMode::Auto);
    assert!(default_cfg.tools.eager.is_none());

    for (mode_str, expected_mode) in [
        ("auto", tools::ToolsLoadMode::Auto),
        ("inline", tools::ToolsLoadMode::Inline),
        ("catalog", tools::ToolsLoadMode::Catalog),
    ] {
        let toml = format!(
            "api_key = \"test-key\"\n\n[tools]\nmode = \"{mode_str}\"\neager = [\" read_file \", \"bash\", \"read_file\"]\n"
        );
        let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&toml)).unwrap();
        assert_eq!(cfg.tools.mode, expected_mode);
        let eager = cfg.tools.eager.as_ref().expect("eager allowlist");
        assert!(eager.contains("read_file"));
        assert!(eager.contains("bash"));
        assert_eq!(eager.len(), 2);

        let cwd = tempfile::tempdir().unwrap();
        let wiring = session_wiring_from_app_config(
            &cfg,
            cwd.path(),
            ProviderScope::new(cfg.api, cfg.route_name.clone(), cfg.model.clone()),
        )
        .unwrap();
        assert_eq!(wiring.workspace_config().tools_config, cfg.tools);
    }

    let empty_eager_toml = "api_key = \"test-key\"\n\n[tools]\nmode = \"auto\"\neager = []\n";
    let empty_eager_cfg = load_config(
        &empty_cli(),
        &EnvSnapshot::default(),
        Some(empty_eager_toml),
    )
    .unwrap();
    assert!(empty_eager_cfg
        .tools
        .eager
        .as_ref()
        .is_some_and(|set| set.is_empty()));

    for bad_tools in [
        "[tools]\nmode = \"bogus\"\n",
        "[tools]\neager = [\"read_file\", \"   \"]\n",
        "[tools]\nunknown_key = true\n",
        "tools = \"not-a-table\"\n",
    ] {
        let toml = format!("api_key = \"test-key\"\n\n{bad_tools}");
        let err = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&toml)).unwrap_err();
        assert!(
            matches!(err, ConfigError::BadToolsConfig(_)),
            "expected BadToolsConfig for {bad_tools:?}, got {err:?}"
        );
    }
}

#[test]
fn custom_role_toml_infers_can_background_bash_false_when_bash_disallowed() {
    let toml = r#"
api_key = "test-key"

[subagents.roles.no_bash_role]
description = "Role without bash"
disallowed_tools = ["bash"]
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(toml)).unwrap();
    let role = cfg.role_catalog.get("no_bash_role").unwrap();
    assert!(!role.can_background_bash);
}

#[test]
fn custom_role_toml_rejects_reserved_name_and_unsafe_model_and_sanitizes_description() {
    let bad_root = r#"
api_key = "test-key"

[subagents.roles.root]
description = "Reserved"
"#;
    assert!(load_config(&empty_cli(), &EnvSnapshot::default(), Some(bad_root)).is_err());

    for bad_model in [
        "\"gpt\\nline\"",
        "\"gpt`x`\"",
        &format!("\"{}\"", "a".repeat(300)),
    ] {
        let toml = format!(
            "api_key = \"test-key\"\n\n[subagents.roles.custom_r]\ndescription = \"ok\"\ndefault_model = {bad_model}\n"
        );
        assert!(
            load_config(&empty_cli(), &EnvSnapshot::default(), Some(&toml)).is_err(),
            "expected error for model {bad_model}"
        );
    }

    let multiline_desc = format!(
        "api_key = \"test-key\"\n\n[subagents.roles.custom_clean]\ndescription = \"line1\\nline2 {}\"\n",
        "z".repeat(600)
    );
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&multiline_desc)).unwrap();
    let role = cfg.role_catalog.get("custom_clean").unwrap();
    assert!(!role.description.contains('\n'));
    assert!(role.description.len() <= agent::MAX_ROLE_DESCRIPTION_BYTES);
}

#[test]
fn custom_role_toml_accepts_thinking_level_aliases() {
    let toml = r#"
api_key = "test-key"

[subagents.roles.kebab_role]
description = "Kebab thinking-level role"
"thinking-level" = "high"

[subagents.roles.snake_role]
description = "Snake thinking_level role"
thinking_level = "low"
"#;
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(toml)).unwrap();
    assert_eq!(
        cfg.role_catalog
            .get("kebab_role")
            .unwrap()
            .default_reasoning_effort,
        Some(protocol::ThinkingLevel::High)
    );
    assert_eq!(
        cfg.role_catalog
            .get("snake_role")
            .unwrap()
            .default_reasoning_effort,
        Some(protocol::ThinkingLevel::Low)
    );
}

#[test]
fn pc_route_final_chat_validates_retention_after_api_override() {
    let file = "api = 'responses'\nauth = 'none'\nmodel = 'gpt-5.6'\nprompt_cache_ttl = '12h'";
    let cli = Cli::try_parse_from(["tandrio", "--api", "chat_completions"]).unwrap();
    assert!(load_config(&cli, &EnvSnapshot::default(), Some(file)).is_err());
    let file = file.replace("'responses'", "'chat_completions'");
    let cli = Cli::try_parse_from(["tandrio", "--api", "responses"]).unwrap();
    assert!(load_config(&cli, &EnvSnapshot::default(), Some(&file)).is_ok());
}

#[test]
fn pc_route_messages_ignored_options() {
    for (fields, names) in [
        ("prompt_cache_mode='explicit'", vec!["prompt_cache_mode"]),
        ("prompt_cache_ttl='12h'", vec!["prompt_cache_ttl"]),
        (
            "prompt_cache_breakpoint='auto'",
            vec!["prompt_cache_breakpoint"],
        ),
        (
            "prompt_cache_mode='explicit'\nprompt_cache_ttl='12h'\nprompt_cache_breakpoint='auto'",
            vec![
                "prompt_cache_mode",
                "prompt_cache_ttl",
                "prompt_cache_breakpoint",
            ],
        ),
    ] {
        for (file_api, cli) in [
            ("messages", empty_cli()),
            (
                "responses",
                Cli::try_parse_from(["tandrio", "--api", "messages"]).unwrap(),
            ),
        ] {
            let file =
                format!("api='{file_api}'\nauth='none'\nmodel='m'\nprompt_cache=false\n{fields}");
            let cfg = load_config(&cli, &EnvSnapshot::default(), Some(&file)).unwrap();
            let warnings = &cfg.catalog.warnings;
            assert_eq!(warnings.len(), 1, "{file}: {warnings:?}");
            assert!(warnings[0].contains("default/m"));
            for name in &names {
                assert!(warnings[0].contains(name));
            }
            assert!(!warnings[0].contains("12h"));
            assert!(!warnings[0].contains("explicit"));
        }
    }
}

#[test]
fn pc_route_defaults() {
    for (host, official, router, xai) in [
        ("API.OPENAI.COM.:8443", true, false, false),
        ("east.openai.azure.com", true, false, false),
        ("east.cognitiveservices.azure.com", true, false, false),
        ("east.services.ai.azure.com", true, false, false),
        ("evilopenai.azure.com", false, false, false),
        ("api.openai.com.evil.example", false, false, false),
        ("api.x.ai", false, false, true),
        ("openrouter.ai", false, true, false),
        ("sub.openrouter.ai", false, true, false),
        ("gateway.example", false, false, false),
    ] {
        for api in ["responses", "chat_completions", "messages"] {
            for (model, supported) in [
                ("gpt-5.5", false),
                ("GPT-5.6-preview", true),
                ("gpt-6", true),
                ("gpt-6beta", false),
                ("deployment", false),
            ] {
                let file = format!("api='{api}'\nbase_url='https://{host}/proxy/v1'\nauth='none'\nmodel='{model}'\nprompt_cache_ttl='30m'");
                let c = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file)).unwrap();
                let policy = &c.prompt_cache;
                assert!(policy.enabled);
                assert!(!policy.shared_prompt_cache);
                assert_eq!(
                    policy.supports_prompt_cache_key,
                    api != "messages" && (official || xai || (!router && api == "responses")),
                    "{api} {host}"
                );
                assert_eq!(
                    policy.session_header.as_deref(),
                    (api != "messages" && xai).then_some("x-grok-conv-id")
                );
                assert_eq!(
                    policy.openai_breakpoints.is_some(),
                    api != "messages" && official && supported,
                    "{file}"
                );
            }
        }
    }
}

#[test]
fn pc_route_final_endpoint() {
    for api in ["responses", "chat_completions"] {
        let file = format!("auth='none'\napi='{api}'\nbase_url='https://openrouter.ai/v1'\nsupports_prompt_cache_key=true");
        assert!(
            load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file))
                .unwrap()
                .prompt_cache
                .supports_prompt_cache_key
        );
        let file = format!("auth='none'\napi='{api}'\nbase_url='https://api.x.ai/v1'\nsupports_prompt_cache_key=false\nprompt_cache_session_header=''");
        let policy = load_config(&empty_cli(), &EnvSnapshot::default(), Some(&file))
            .unwrap()
            .prompt_cache;
        assert!(!policy.supports_prompt_cache_key);
        assert!(policy.session_header.is_none());
    }
    for via_env in [false, true] {
        for (before, after, xai) in [
            ("api.x.ai", "gateway.invalid", false),
            ("gateway.invalid", "api.x.ai", true),
        ] {
            let file =
                format!("auth='none'\napi='chat_completions'\nbase_url='https://{before}/v1'");
            let mut cli = empty_cli();
            let mut env = EnvSnapshot::default();
            let url = format!("https://{after}/v1");
            if via_env {
                env.base_url = Some(url);
            } else {
                cli.base_url = Some(url);
            }
            let c = load_config(&cli, &env, Some(&file)).unwrap();
            assert_eq!(c.prompt_cache.supports_prompt_cache_key, xai);
            assert_eq!(
                c.prompt_cache.session_header.as_deref(),
                xai.then_some("x-grok-conv-id")
            );
            assert_eq!(
                c.catalog.providers[0].models[0].prompt_cache,
                c.prompt_cache
            );
        }
    }
}

#[test]
fn pc_route_provider_model_inheritance_and_invalid_entry() {
    let file = r#"
prompt_cache = false
[small_model]
provider = "r"
model = "child"
[[providers]]
id = "r"
api = "responses"
auth = "none"
base_url = "https://openrouter.ai/v1"
supports_prompt_cache_key = true
shared_prompt_cache = true
prompt_cache_key = "parent"
prompt_cache_session_header = "x-session"
supports_prompt_cache_breakpoints = true
prompt_cache_mode = "implicit"
models = [
    {id = "child", prompt_cache = true, shared_prompt_cache = false, prompt_cache_key = "  ", prompt_cache_session_header = "", prompt_cache_mode = "explicit"},
    {id = "parent"},
    {id = "bad", prompt_cache_session_header = "invalid secret"},
]
"#;
    let c = load_config(&empty_cli(), &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(c.catalog.providers.len(), 1);
    let models = &c.catalog.providers[0].models;
    assert_eq!(models.len(), 2);
    let p = &models[0].prompt_cache;
    assert!(!p.enabled);
    assert!(p.supports_prompt_cache_key);
    assert!(!p.shared_prompt_cache);
    assert!(p.pinned_key.is_none() && p.session_header.is_none());
    assert_eq!(
        p.openai_breakpoints.unwrap().mode,
        protocol::PromptCacheMode::Explicit
    );
    assert_eq!(&c.small_model.unwrap().endpoint.prompt_cache, p);
    let parent = &models[1].prompt_cache;
    assert!(parent.shared_prompt_cache);
    assert_eq!(parent.pinned_key.as_deref(), Some("parent"));
    assert_eq!(parent.session_header.as_deref(), Some("x-session"));
    assert!(c
        .catalog
        .warnings
        .iter()
        .any(|w| w.contains("r/bad") && w.contains("prompt_cache_session_header")));
    assert!(!c
        .catalog
        .warnings
        .iter()
        .any(|w| w.contains("invalid secret")));
    let cli = Cli::try_parse_from(["tandrio", "--model", "r/bad"]).unwrap();
    assert!(load_config(&cli, &EnvSnapshot::default(), Some(file)).is_err());
}

#[test]
fn pc_route_messages_provider_model_diagnostics_are_local_and_repeatable() {
    let file = r#"
[[providers]]
id = "msg"
api = "messages"
base_url = "https://api.x.ai/v1"
auth = "none"
prompt_cache_mode = "implicit"
supports_prompt_cache_key = true
prompt_cache_session_header = "x-session"
models = [{ id = "a" }, { id = "b", prompt_cache_mode = "explicit", prompt_cache_ttl = "12h", prompt_cache_breakpoint = "none" }]
[[providers]]
id = "plain"
api = "messages"
base_url = "https://example.invalid/v1"
auth = "none"
models = [{ id = "c" }]
"#;
    let catalog = tandrio::load_provider_catalog(Some(file), "a").unwrap();
    assert_eq!(
        catalog,
        tandrio::load_provider_catalog(Some(file), "a").unwrap()
    );
    assert_eq!(catalog.warnings.len(), 2);
    assert_eq!(
        catalog.warnings,
        [
            "msg/a: Messages ignores prompt_cache_mode",
            "msg/b: Messages ignores prompt_cache_mode, prompt_cache_ttl, prompt_cache_breakpoint",
        ]
    );
    for m in &catalog.providers[0].models {
        assert!(!m.prompt_cache.supports_prompt_cache_key);
        assert!(m.prompt_cache.openai_breakpoints.is_none());
        assert_eq!(m.prompt_cache.session_header.as_deref(), Some("x-session"));
    }
    let file = file
        .replace("api = \"messages\"", "api = \"responses\"")
        .replace(
            "prompt_cache_mode = \"explicit\"",
            "prompt_cache_mode = \"implicit\"",
        );
    assert!(tandrio::load_provider_catalog(Some(&file), "a")
        .unwrap()
        .warnings
        .is_empty());
}

#[test]
fn pc_route_final_endpoint_preserves_unselected_model_and_validates_disabled() {
    let file = r#"
prompt_cache = false
api = "chat_completions"
base_url = "https://off.example/v1"
auth = "none"
models = [{id = "m"}, {id = "gpt-5.6", prompt_cache_mode = "explicit"}]
"#;
    let cli = Cli::try_parse_from([
        "tandrio",
        "--model",
        "m",
        "--base-url",
        "https://api.openai.com/v1",
    ])
    .unwrap();
    let cfg = load_config(&cli, &EnvSnapshot::default(), Some(file)).unwrap();
    assert_eq!(cfg.catalog.providers[0].models.len(), 2);
    assert!(cfg.catalog.warnings.is_empty());
    let file = file.replace("off.example", "api.openai.com").replace(
        "prompt_cache_mode = \"explicit\"",
        "prompt_cache_ttl = \"12h\"",
    );
    let cfg = load_config(&cli, &EnvSnapshot::default(), Some(&file)).unwrap();
    assert_eq!(cfg.catalog.providers[0].models.len(), 1);
    assert!(cfg
        .catalog
        .warnings
        .iter()
        .any(|w| w.contains("default/gpt-5.6") && w.contains("prompt_cache_ttl")));
    let cli = Cli::try_parse_from(["tandrio", "--model", "default/gpt-5.6"]).unwrap();
    assert!(load_config(&cli, &EnvSnapshot::default(), Some(&file)).is_err());
}

mod resume_source_and_eligibility_tests {
    use super::*;
    use std::io::Write;
    use std::time::{Duration, SystemTime};

    fn set_mtime(path: &Path, time: SystemTime) {
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(time)
            .unwrap();
    }

    fn write_v4_session(
        path: &Path,
        namespace: &str,
        creation_source: Option<protocol::SessionCreationSource>,
        prompt: &str,
        manual_title: Option<&str>,
    ) {
        let header = format!(r#"{{"schema_version":{}}}"#, chat::JSONL_SCHEMA_VERSION);
        let watermark = serde_json::json!({
            "type": "identity_watermark",
            "version": 1,
            "namespace": namespace,
            "history_epoch": 0,
            "next_sequence": 1,
        });
        let sys = protocol::ConversationItem::system("sys");
        let mut file = std::fs::File::create(path).unwrap();
        writeln!(file, "{header}").unwrap();
        writeln!(file, "{}", serde_json::to_string(&watermark).unwrap()).unwrap();
        writeln!(file, "{}", serde_json::to_string(&sys).unwrap()).unwrap();
        if let Some(source) = creation_source {
            let meta = protocol::ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: None,
                manual: false,
                creation_source: Some(source),
            });
            writeln!(file, "{}", serde_json::to_string(&meta).unwrap()).unwrap();
        }
        let user = protocol::ConversationItem::user(prompt);
        writeln!(file, "{}", serde_json::to_string(&user).unwrap()).unwrap();
        if let Some(title) = manual_title {
            let rename = protocol::ConversationItem::SessionMeta(protocol::SessionMetaItem {
                title: Some(title.into()),
                manual: true,
                creation_source: None,
            });
            writeln!(file, "{}", serde_json::to_string(&rename).unwrap()).unwrap();
        }
        file.sync_all().unwrap();
    }

    #[test]
    fn resume_without_id_skips_headless_sessions() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
        chat::ensure_private_session_dir(&dir).unwrap();

        let (interactive_id, interactive_path) = chat::create_session_file(&dir).unwrap();
        write_v4_session(
            &interactive_path,
            "0123456789abcdef0123456789abcdef",
            Some(protocol::SessionCreationSource::Interactive),
            "interactive session prompt",
            None,
        );

        let (headless_id, headless_path) = chat::create_session_file(&dir).unwrap();
        write_v4_session(
            &headless_path,
            "fedcba9876543210fedcba9876543210",
            Some(protocol::SessionCreationSource::Headless),
            "headless prompt",
            None,
        );

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        set_mtime(&interactive_path, base);
        set_mtime(&headless_path, base + Duration::from_secs(20));

        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(interactive_path.clone()),
            "bare --resume must skip tagged headless sessions"
        );
        assert_eq!(
            lookup_resume_path(
                Some(home.path()),
                cwd.path(),
                &Some(Some(headless_id.clone()))
            )
            .unwrap(),
            Some(headless_path.clone()),
            "explicit --resume <id> must still open a headless session"
        );

        // Corrupt a data record AFTER valid headless SessionMeta: bare --resume still skips to interactive.
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&headless_path)
            .unwrap();
        writeln!(
            f,
            r#"{{"type":"tool_result","tool_call_id":"c1","content":"ok","acp_identity":123}}"#
        )
        .unwrap();
        drop(f);
        set_mtime(&headless_path, base + Duration::from_secs(30));

        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(interactive_path.clone()),
            "bare --resume must skip a newer corrupted-tail headless log cleanly"
        );

        // Legacy session missing creation_source remains eligible for bare --resume.
        let (_legacy_id, legacy_path) = chat::create_session_file(&dir).unwrap();
        write_v4_session(
            &legacy_path,
            "11111111111111111111111111111111",
            None,
            "legacy prompt",
            None,
        );
        set_mtime(&legacy_path, base + Duration::from_secs(40));

        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(legacy_path),
            "legacy session without creation_source stays eligible for bare --resume"
        );
        assert!(!interactive_id.is_empty());
    }

    #[test]
    fn long_first_prompt_is_resumable_from_both_entry_points() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
        chat::ensure_private_session_dir(&dir).unwrap();

        let (id, path) = chat::create_session_file(&dir).unwrap();
        let long_prompt = "long-first-prompt-".repeat(4 * 1024);
        assert!(long_prompt.len() > 64 * 1024);
        write_v4_session(
            &path,
            "22222222222222222222222222222222",
            Some(protocol::SessionCreationSource::Interactive),
            &long_prompt,
            None,
        );

        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(path.clone()),
            "bare --resume must accept >64 KiB first prompt"
        );
        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(Some(id))).unwrap(),
            Some(path.clone())
        );
        match chat::inspect_resume_candidate(&path, true) {
            Some(chat::ResumeEligibility::Resumable(meta)) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
                assert!(meta.title.starts_with("long-first-prompt-"));
            }
            other => panic!("expected Resumable for >64 KiB first prompt, got {other:?}"),
        }
    }

    #[test]
    fn bare_resume_accepts_torn_tail_but_reports_terminated_corruption() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
        chat::ensure_private_session_dir(&dir).unwrap();

        let (_older_id, older_path) = chat::create_session_file(&dir).unwrap();
        write_v4_session(
            &older_path,
            "33333333333333333333333333333333",
            Some(protocol::SessionCreationSource::Interactive),
            "older valid interactive",
            None,
        );

        let (unreadable_id, unreadable_path) = chat::create_session_file(&dir).unwrap();
        write_v4_session(
            &unreadable_path,
            "44444444444444444444444444444444",
            Some(protocol::SessionCreationSource::Interactive),
            "corrupted interactive",
            None,
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&unreadable_path)
            .unwrap()
            .write_all(b"{\"type\":\"user\",\"content\":\"torn")
            .unwrap();

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_100);
        set_mtime(&older_path, base);
        set_mtime(&unreadable_path, base + Duration::from_secs(10));

        let before = std::fs::read(&unreadable_path).unwrap();
        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(unreadable_path.clone()),
        );
        assert_eq!(std::fs::read(&unreadable_path).unwrap(), before);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&unreadable_path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        set_mtime(&unreadable_path, base + Duration::from_secs(10));

        let cli_error = lookup_resume_path(Some(home.path()), cwd.path(), &Some(None))
            .unwrap_err()
            .to_string();
        assert!(
            cli_error.contains(&unreadable_id) && cli_error.contains("--resume <id>"),
            "unexpected error for unreadable newest candidate: {cli_error}"
        );
    }

    #[test]
    fn resume_without_id_breaks_same_mtime_ties_by_reverse_filename() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let dir = chat::sessions_dir(home.path(), cwd.path()).unwrap();
        chat::ensure_private_session_dir(&dir).unwrap();

        let path_a = dir.join("00000000-0000-7000-8000-000000000001.jsonl");
        let path_b = dir.join("00000000-0000-7000-8000-000000000002.jsonl");
        write_v4_session(
            &path_a,
            "55555555555555555555555555555555",
            Some(protocol::SessionCreationSource::Interactive),
            "tie a",
            None,
        );
        write_v4_session(
            &path_b,
            "66666666666666666666666666666666",
            Some(protocol::SessionCreationSource::Interactive),
            "tie b",
            None,
        );
        let same_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_200);
        set_mtime(&path_a, same_time);
        set_mtime(&path_b, same_time);

        assert_eq!(
            lookup_resume_path(Some(home.path()), cwd.path(), &Some(None)).unwrap(),
            Some(path_b)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_creation_source_written_at_launch_and_preserved_on_resume() {
        let home_dir = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(home_dir.path()).unwrap();
        let work_dir = tempfile::tempdir().unwrap();
        let work_path = std::fs::canonicalize(work_dir.path()).unwrap();
        let storage_root = home_path.clone();

        let scope = protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "mock",
            "mock-model",
        );
        let (inter_sampler, _) = sampler::scripted_handle(vec![completed_text("inter-reply")]);
        let inter_wiring = tandrio::interactive_session_wiring(
            SessionWiring::new(scope.clone())
                .with_storage(chat::SessionStorageLayout {
                    root: storage_root.clone(),
                })
                .with_sampler_override(inter_sampler),
        );
        let inter = shell::AgentHost::new_session_with_max_turns(
            work_path.clone(),
            unused_sampler_config(),
            std::sync::Arc::new(tools::AtomicPermission::deny_by_default()),
            None,
            None,
            inter_wiring,
        )
        .await
        .unwrap();
        assert!(matches!(
            prompt_and_wait(&inter, "p-inter", "interactive prompt").await,
            TurnOutcome::Completed { .. }
        ));
        let inter_path = inter.session_path();
        inter.shutdown().await.unwrap();
        inter.shutdown_history().await.unwrap();
        drop(inter);

        let (head_sampler, _) = sampler::scripted_handle(vec![completed_text("head-reply")]);
        let head_wiring = tandrio::headless_session_wiring(
            SessionWiring::new(scope.clone())
                .with_storage(chat::SessionStorageLayout {
                    root: storage_root.clone(),
                })
                .with_sampler_override(head_sampler),
        );
        let head = shell::AgentHost::new_session_with_max_turns(
            work_path.clone(),
            unused_sampler_config(),
            std::sync::Arc::new(tools::AtomicPermission::deny_by_default()),
            None,
            None,
            head_wiring,
        )
        .await
        .unwrap();
        assert!(matches!(
            prompt_and_wait(&head, "p-head", "headless prompt").await,
            TurnOutcome::Completed { .. }
        ));
        let headless_path = head.session_path();
        head.shutdown().await.unwrap();
        head.shutdown_history().await.unwrap();
        drop(head);

        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_500);
        set_mtime(&inter_path, base);
        set_mtime(&headless_path, base + Duration::from_secs(10));

        match chat::inspect_resume_log(&inter_path) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Interactive)
                );
            }
            other => panic!("expected interactive Resumable meta, got {other:?}"),
        }
        match chat::inspect_resume_log(&headless_path) {
            chat::ResumeEligibility::Resumable(meta) => {
                assert_eq!(
                    meta.creation_source,
                    Some(protocol::SessionCreationSource::Headless)
                );
            }
            other => panic!("expected headless Resumable meta, got {other:?}"),
        }

        // Bare --resume skips newer headless session and picks older interactive session.
        assert_eq!(
            lookup_resume_path(Some(&home_path), &work_path, &Some(None)).unwrap(),
            Some(inter_path)
        );

        // Resuming the headless session interactively must NOT backfill or overwrite creation_source.
        let (sampler, _probe) = sampler::scripted_handle(vec![]);
        let interactive_wiring = tandrio::interactive_session_wiring(
            SessionWiring::new(scope)
                .with_storage(chat::SessionStorageLayout { root: storage_root })
                .with_sampler_override(sampler),
        );

        let resumed = shell::AgentHost::new_session_with_max_turns(
            work_path,
            unused_sampler_config(),
            std::sync::Arc::new(tools::AtomicPermission::deny_by_default()),
            Some(headless_path.clone()),
            None,
            interactive_wiring,
        )
        .await
        .unwrap();
        let items = resumed.items().await.unwrap();
        let sources: Vec<_> = items
            .iter()
            .filter_map(|item| match item {
                protocol::ConversationItem::SessionMeta(meta) => meta.creation_source,
                _ => None,
            })
            .collect();
        assert_eq!(sources, vec![protocol::SessionCreationSource::Headless]);
        resumed.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn config_flag_outside_acp_login_exits_2_before_loading_config() {
    let home = tempfile::tempdir().unwrap();
    let config_dir = home.path().join(".tandrio");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("config.toml"), "not = [valid = toml\n").unwrap();

    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("bad.toml"), "broken = [\n").unwrap();

    let uncreated_state_dir = work.path().join("uncreated_acp_state");
    let uncreated_state_str = uncreated_state_dir.to_str().unwrap();

    let bin = env!("CARGO_BIN_EXE_tandrio");
    let cases: [Vec<&str>; 5] = [
        vec!["--config", "bad.toml"],
        vec!["-p", "hi", "--config", "bad.toml"],
        vec!["--acp", "--config", "bad.toml"],
        vec![
            "--acp-state-dir",
            uncreated_state_str,
            "--config",
            "bad.toml",
        ],
        vec![
            "--acp",
            "--acp-state-dir",
            uncreated_state_str,
            "--config",
            "bad.toml",
        ],
    ];

    for args in &cases {
        let output = std::process::Command::new(bin)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home.path())
            .env("TANDRIO_HOME", &config_dir)
            .current_dir(work.path())
            .stdin(std::process::Stdio::null())
            .args(args)
            .output()
            .expect("spawn tandrio binary");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(2),
            "expected exit 2 for {args:?}, stderr: {stderr}"
        );
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout for {args:?}, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(
            stderr.contains("--config") && stderr.contains("--acp-login"),
            "stderr for {args:?} must mention --config and --acp-login, got: {stderr}"
        );
        let lower = stderr.to_ascii_lowercase();
        assert!(
            !lower.contains("toml") && !lower.contains("parse"),
            "stderr for {args:?} must fail before parsing TOML config, got: {stderr}"
        );
        assert!(
            !uncreated_state_dir.exists(),
            "ACP state dir must not be created when --config is rejected for {args:?}"
        );
    }

    for args in &cases {
        let mut argv = vec!["tandrio"];
        argv.extend(args.iter().copied());
        let cli = Cli::try_parse_from(argv).expect("parse cli args");
        let code = run(cli, EnvSnapshot::default(), Some(home.path().to_path_buf())).await;
        assert_eq!(code, 2, "run() must exit 2 for {args:?}");
        assert!(
            !uncreated_state_dir.exists(),
            "run() must not create ACP state dir for {args:?}"
        );
    }
}

#[tokio::test]
async fn missing_default_config_starts_with_empty_file_in_tui_headless_and_acp() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_tandrio");

    // 1. In-process startup loaders treat missing default config as empty.
    let tui_home = tempfile::tempdir().unwrap();
    let tui_cfg = load_startup_config(&empty_cli(), &key_env(), Some(tui_home.path()))
        .expect("missing TUI config should load defaults with env api_key");
    assert_eq!(tui_cfg.api_key.as_deref(), Some("test-key"));
    assert!(!config_path(tui_home.path()).exists());

    let mut headless_cli = empty_cli();
    headless_cli.print = true;
    headless_cli.prompt = Some("hi".into());
    let headless_cfg = load_startup_config(&headless_cli, &key_env(), Some(tui_home.path()))
        .expect("missing -p config should load defaults with env api_key");
    assert_eq!(headless_cfg.api_key.as_deref(), Some("test-key"));
    assert!(!config_path(tui_home.path()).exists());

    let acp_home = tempfile::tempdir().unwrap();
    let acp_cli = Cli::try_parse_from([
        "tandrio",
        "--acp",
        "--acp-state-dir",
        acp_home.path().to_str().unwrap(),
    ])
    .unwrap();
    let acp_cfg = load_startup_config(&acp_cli, &EnvSnapshot::default(), Some(acp_home.path()))
        .expect("missing ACP config should succeed even without api key");
    assert!(acp_cfg.api_key.is_none());
    assert!(!config_path(acp_home.path()).exists());

    // 2. TUI binary passes config load with empty home and reaches TTY requirement.
    let tui_out = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", tui_home.path())
        .env("TANDRIO_API_KEY", "test-key")
        .stdin(Stdio::null())
        .output()
        .expect("spawn tui binary");
    let tui_stderr = String::from_utf8_lossy(&tui_out.stderr);
    assert!(
        tui_stderr.contains("requires a TTY"),
        "expected TUI to pass empty config load and hit TTY check, got: {tui_stderr}"
    );
    assert!(!config_path(tui_home.path()).exists());

    // 3. Headless (-p) binary runs a real turn against mock HTTP endpoint with missing config file.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mock_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
    let serve = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            tokio::select! {
                _ = &mut done_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut sock, _)) = accepted else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(n) = sock.read(&mut buf).await else { return };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        if first_line.starts_with("GET ") && first_line.contains("/models") {
                            let body = r#"{"data":[{"id":"gpt-5"}]}"#;
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        } else {
                            let body = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    });
                }
            }
        }
    });
    let headless_out = tokio::task::spawn_blocking({
        let home = tui_home.path().to_path_buf();
        let url = mock_url.clone();
        move || {
            Command::new(bin)
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", &home)
                .env("TANDRIO_API_KEY", "test-key")
                .args(["-p", "hi", "--base-url", &url])
                .stdin(Stdio::null())
                .output()
                .expect("spawn headless binary")
        }
    })
    .await
    .unwrap();
    let _ = done_tx.send(());
    serve.await.unwrap();
    assert!(
        headless_out.status.success(),
        "headless -p with missing config failed: {}",
        String::from_utf8_lossy(&headless_out.stderr)
    );
    assert!(String::from_utf8_lossy(&headless_out.stdout).contains("ok"));
    assert!(!config_path(tui_home.path()).exists());

    // 4. ACP binary initializes cleanly with missing config file.
    let mut acp_child = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", acp_home.path())
        .args(["--acp", "--acp-state-dir"])
        .arg(acp_home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn acp binary");
    {
        let stdin = acp_child.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{}",
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"protocolVersion": 1, "clientCapabilities": {"auth": {"terminal": true}}}
            })
        )
        .unwrap();
        stdin.flush().unwrap();
    }
    let mut stdout_reader = BufReader::new(acp_child.stdout.take().unwrap());
    let mut line = String::new();
    stdout_reader.read_line(&mut line).unwrap();
    let init_resp: serde_json::Value =
        serde_json::from_str(&line).expect("valid ACP JSON response");
    assert!(init_resp.get("result").is_some(), "{init_resp}");
    drop(acp_child.stdin.take());
    let acp_status = acp_child.wait().unwrap();
    assert!(acp_status.success(), "acp exited with {acp_status}");
    assert!(!config_path(acp_home.path()).exists());
}

#[test]
fn corrupt_toml_returns_invalid_data_preserves_file_and_redacts_secret_sentinel() {
    use std::io::ErrorKind;
    use std::process::{Command, Stdio};

    let home = tempfile::tempdir().unwrap();
    let cfg_path = config_path(home.path());
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    let raw_bytes = b"model = \"gpt-5\"\napi_key = \"sk-secret-sentinel-987654\n";
    std::fs::write(&cfg_path, raw_bytes).unwrap();

    // 1. In-process load_startup_config and load_config_from_path checks.
    for err in [
        load_startup_config(&empty_cli(), &key_env(), Some(home.path())).unwrap_err(),
        tandrio::load_config_from_path(&empty_cli(), &key_env(), &cfg_path).unwrap_err(),
    ] {
        assert!(err.is_invalid_toml(), "{err:?}");
        assert_eq!(err.io_error_kind(), ErrorKind::InvalidData);
        let Some(tandrio::ConfigValueOrigin::File(loc)) = err.origin() else {
            panic!("expected File origin, got {err:?}");
        };
        assert_eq!(loc.path, cfg_path);
        assert_eq!(loc.line, 2);
        assert!(loc.column >= 1);

        let diag = err.startup_diagnostic();
        let single = diag.format_single_line();
        assert!(
            single.starts_with(&format!(
                "{}:{}:{}: ",
                cfg_path.display(),
                loc.line,
                loc.column
            )),
            "unexpected diagnostic line: {single}"
        );
        assert!(!single.contains('\n'), "{single}");
        assert!(!single.contains("sk-secret-sentinel-987654"), "{single}");
    }

    // Missing span falls back to 1:1.
    let no_span_err = ConfigError::InvalidTomlDetail {
        message: "syntax error".into(),
    }
    .with_origin(tandrio::ConfigValueOrigin::File(tandrio::ConfigLocation {
        path: cfg_path.clone(),
        line: 1,
        column: 1,
    }));
    assert!(no_span_err
        .startup_diagnostic()
        .format_single_line()
        .starts_with(&format!("{}:1:1: ", cfg_path.display())));

    // 2. Subprocess checks across TUI, -p, and ACP.
    let bin = env!("CARGO_BIN_EXE_tandrio");
    let state_arg = home.path().to_str().unwrap();
    let cases: [Vec<&str>; 3] = [
        vec![],
        vec!["-p", "hello"],
        vec!["--acp", "--acp-state-dir", state_arg],
    ];
    for args in &cases {
        let out = Command::new(bin)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home.path())
            .env("TANDRIO_API_KEY", "sk-env-unused-sentinel")
            .stdin(Stdio::null())
            .args(args)
            .output()
            .expect("spawn tandrio binary");
        assert!(!out.status.success(), "expected failure for {args:?}");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(
            out.stdout.is_empty(),
            "stdout must stay empty for {args:?}: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!(
            lines.len(),
            1,
            "stderr must be strictly single-line for {args:?}, got:\n{stderr}"
        );
        let line = lines[0];
        let expected_prefix = format!("{}:2:", cfg_path.display());
        assert!(
            line.starts_with(&expected_prefix),
            "stderr must start with {expected_prefix} for {args:?}, got: {line}"
        );
        assert!(
            !line.contains("sk-secret-sentinel-987654"),
            "secret leaked in {args:?}: {line}"
        );
        assert!(
            !line.contains("api_key = \"sk-"),
            "raw TOML excerpt leaked in {args:?}: {line}"
        );
        assert!(
            !stderr.contains("TOML parse error at line"),
            "raw parser chain leaked in {args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Example ~/.tandrio/config.toml:"),
            "example TOML block must be omitted in {args:?}: {stderr}"
        );
        assert_eq!(
            std::fs::read(&cfg_path).unwrap(),
            raw_bytes,
            "corrupt config file must remain untouched for {args:?}"
        );
        let dir_entries: Vec<_> = std::fs::read_dir(cfg_path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            dir_entries,
            vec!["config.toml".to_string()],
            "no backup files may be created for {args:?}: {dir_entries:?}"
        );
    }
}

fn startup_stderr(home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env_clear()
        .env("HOME", home)
        .env("TANDRIO_HOME", home.join(".tandrio"))
        .env("TANDRIO_API_KEY", "unrelated-default-key")
        .current_dir(home)
        .arg("-p")
        .args(args)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(out.stdout.is_empty());
    let diagnostic = String::from_utf8(out.stderr).unwrap();
    assert!(!diagnostic.contains("unrelated-default-key"));
    diagnostic
}

#[test]
fn invalid_api_never_echoes_the_rejected_value() {
    let home = tempfile::tempdir().unwrap();
    for prefix in ["", "[[providers]]\nid='relay'\n"] {
        write_startup_file(home.path(), &format!(
            "{prefix}api='private-canary'\napi_key='private-canary'\nbase_url='https://example.invalid'\n"
        ));
        let error = load_startup_config(&empty_cli(), &key_env(), Some(home.path())).unwrap_err();
        assert!(matches!(error.root(), ConfigError::BadApi(_)));
        for message in [error.to_string(), startup_stderr(home.path(), &[])] {
            assert!(message.contains("Set api to chat_completions"), "{message}");
            assert!(!message.contains("private-canary"), "{message}");
        }
    }
}

#[test]
fn selected_model_failure_never_points_to_a_rejected_sibling() {
    let home = tempfile::tempdir().unwrap();
    for (target, sibling, expected) in [
        (
            "reasoning=true",
            "context_window='oops'",
            "thinking_level_map",
        ),
        (
            "reasoning=true",
            "context_window=4096",
            "thinking_level_map",
        ),
        (
            "headers={'bad name'='private-canary'}",
            "headers={Authorization=42}",
            "Check header names",
        ),
    ] {
        write_startup_file(home.path(), &format!(
            "provider='relay'\nmodel='target'\n[[providers]]\nid='relay'\nbase_url='https://example.invalid'\nauth='none'\n[[providers.models]]\nid='target'\n{target}\n[[providers.models]]\nid='other'\n{sibling}\n"
        ));
        let message = startup_stderr(home.path(), &[]);
        assert!(
            message.contains("config.toml:7:")
                && message.contains("relay/target")
                && message.contains(expected)
                && !message.contains("private-canary")
                && !message.contains("other"),
            "{message}"
        );
        if sibling == "context_window='oops'" {
            let other = startup_stderr(home.path(), &["--model", "relay/other"]);
            assert!(
                other.contains("config.toml:10:")
                    && other.contains("relay/other")
                    && other.contains("context_window")
                    && !other.contains("thinking_level_map"),
                "{other}"
            );
        }
    }
}

#[test]
fn selected_provider_diagnostic_does_not_change_public_error_or_priority() {
    let home = tempfile::tempdir().unwrap();
    let path = write_startup_file(home.path(), "");
    for (first, second, hint) in [
        ("", "", "api_key_env"),
        ("api_key=123", "api_key=456", "api_key to a string"),
        ("auth='bad'", "", "api_key_env"),
    ] {
        std::fs::write(&path, format!("provider='relay'\n[[providers]]\nid='other'\nbase_url='https://example.invalid'\n{first}\n[[providers]]\nid='relay'\nbase_url='https://example.invalid'\n{second}\n")).unwrap();
        let err = load_startup_config(&empty_cli(), &key_env(), Some(home.path())).unwrap_err();
        // Exhaustive destructuring is part of the pre-existing public API.
        let ConfigError::Located { error, origin } = err else {
            panic!("expected location")
        };
        assert!(matches!(origin, tandrio::ConfigValueOrigin::File(_)));
        match first {
            "" => assert!(matches!(*error, ConfigError::MissingApiKey)),
            "auth='bad'" => assert!(matches!(*error, ConfigError::BadAuth)),
            _ => assert!(matches!(*error, ConfigError::StartupFailed(_))),
        }
        let message = startup_stderr(home.path(), &[]);
        assert!(
            message.contains("relay") && message.contains(hint) && !message.contains("other"),
            "{message}"
        );
        let override_message = startup_stderr(home.path(), &["--model", "other/m"]);
        assert!(
            override_message.contains("other") && !override_message.contains("relay"),
            "{override_message}"
        );
    }
}

#[test]
fn rejected_provider_identifiers_are_safe_in_config_diagnostics() {
    let home = tempfile::tempdir().unwrap();
    for setting in [
        "api_key='private-canary'",
        "headers={Authorization='Bearer private-canary'}",
    ] {
        write_startup_file(home.path(), &format!("[[providers]]\nid='private-canary'\nbase_url='https://example.invalid'\nauth='bad'\n{setting}\n"));
        let message = startup_stderr(home.path(), &[]);
        assert!(
            message.contains("invalid auth") && !message.contains("private-canary"),
            "{message}"
        );
    }
}

#[test]
fn invalid_model_and_cache_fields_explain_the_actual_failure() {
    let home = tempfile::tempdir().unwrap();
    let path = write_startup_file(home.path(), "");
    for (config, expected) in [
        (
            "prompt_cache = 'private-sentinel'",
            "prompt_cache to true or false",
        ),
        (
            "prompt_cache_ttl = true",
            "prompt_cache_ttl to a string (30m or 12h)",
        ),
        (
            "[[providers.models]]\nid='m'\ncontext_window='private-sentinel'",
            "context_window to a positive integer",
        ),
        (
            "[[providers.models]]\nid='m'\nreasoning=true",
            "thinking_level_map",
        ),
        (
            "[[providers.models]]\nid='m'\nheaders={Authorization=123456}",
            "headers to a table of string values",
        ),
    ] {
        std::fs::write(&path, format!("[[providers]]\nid='relay'\nbase_url='https://example.invalid'\nauth='none'\n{config}\n")).unwrap();
        let text = startup_stderr(home.path(), &[]);
        assert!(text.contains(expected) && text.contains("relay"), "{text}");
        for value in [
            "private-sentinel",
            "123456",
            "Authorization",
            "non-empty string id",
        ] {
            assert!(!text.contains(value), "{text}");
        }
    }
    std::fs::write(&path, "auth='none'\n[[models]]\nid='m'\nreasoning=true\n").unwrap();
    let text = startup_stderr(home.path(), &[]);
    assert!(
        text.contains("[[models]]")
            && text.contains("thinking_level_map")
            && !text.contains("providers.models"),
        "{text}"
    );
    std::fs::write(&path, "api_key = 'private-sentinel' garbage\n").unwrap();
    let text = startup_stderr(home.path(), &[]);
    assert!(
        text.contains("trailing text") && !text.contains("private-sentinel"),
        "{text}"
    );
}

#[test]
fn rejected_selected_provider_keeps_unknown_model_and_explains_the_failure() {
    let home = tempfile::tempdir().unwrap();
    let path = config_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for (setting, hint) in [
        ("", "api_key_env"),
        ("api_key = 123456", "api_key to a string"),
    ] {
        std::fs::write(&path, format!("provider = 'relay'\nmodel = 'm'\n[[providers]]\nid = 'relay'\nbase_url = 'https://example.invalid'\n{setting}\n[[providers]]\nid = 'other'\nbase_url = 'https://example.invalid'\nauth = 'none'\n[[providers.models]]\nid = 'm'\n")).unwrap();
        let err = load_startup_config(&empty_cli(), &EnvSnapshot::default(), Some(home.path()))
            .unwrap_err();
        assert!(matches!(err.root(), ConfigError::UnknownModel(_)));
        let text = startup_stderr(home.path(), &[]);
        assert!(
            text.contains("relay") && text.contains(hint) && !text.contains("123456"),
            "{text}"
        );
    }
}

#[test]
fn provider_startup_diagnostics_point_to_fields_without_values() {
    let home = tempfile::tempdir().unwrap();
    let path = config_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    for (entry, expected) in [
        ("api_kye = 'private-sentinel'", "api_key_env"),
        ("api_key = 123456789", "api_key to a string"),
        (
            "headers = { Authorization = 123456789 }",
            "headers to a table of string values",
        ),
        ("auth = 'private-sentinel'", "Set auth to api_key or none"),
    ] {
        std::fs::write(
            &path,
            format!("[[providers]]\nid = 'relay'\nbase_url = 'https://example.invalid'\n{entry}\n"),
        )
        .unwrap();
        let err = load_startup_config(&empty_cli(), &key_env(), Some(home.path())).unwrap_err();
        assert!(matches!(
            err.root(),
            ConfigError::MissingApiKey | ConfigError::StartupFailed(_) | ConfigError::BadAuth
        ));
        let text = startup_stderr(home.path(), &[]);
        for part in ["config.toml:", "relay", expected] {
            assert!(text.contains(part), "{text}");
        }
        for secret in [
            "private-sentinel",
            "123456789",
            "Authorization",
            "TANDRIO_API_KEY",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[test]
fn startup_diagnostic_works_with_and_without_tracing_subscriber() {
    use std::sync::{Arc, Mutex};

    let home = tempfile::tempdir().unwrap();
    let cfg_path = config_path(home.path());
    std::fs::create_dir_all(cfg_path.parent().unwrap()).unwrap();
    std::fs::write(&cfg_path, "api_key = \"sk-secret-sentinel-987654\n").unwrap();
    let err = load_startup_config(&empty_cli(), &key_env(), Some(home.path())).unwrap_err();

    // 1. Without tracing subscriber: writes single sanitized line to stderr.
    for acp in [false, true] {
        let mut stderr = Vec::new();
        tandrio::emit_startup_config_diagnostic(&err, acp, &mut stderr);
        let text = String::from_utf8(stderr).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "acp={acp}: {text}");
        assert!(lines[0].starts_with(&format!("{}:1:", cfg_path.display())));
        assert!(text.contains("Use a quoted string for api_key"), "{text}");
        assert!(!text.contains("sk-secret-sentinel-987654"));
        assert!(!text.contains("Example ~/.tandrio/config.toml:"));
    }

    // 2. With installed startup tracing subscriber: records redacted error event AND writes single line to stderr.
    #[derive(Clone, Default)]
    struct StartupCapture(Arc<Mutex<Vec<(tracing::Level, String, String)>>>);
    struct FieldCollector(String);
    impl tracing::field::Visit for FieldCollector {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            use std::fmt::Write;
            let _ = write!(&mut self.0, " {}={:?}", field.name(), value);
        }
        fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
            use std::fmt::Write;
            let _ = write!(&mut self.0, " {}={}", field.name(), value);
        }
    }
    impl tracing::Subscriber for StartupCapture {
        fn enabled(&self, meta: &tracing::Metadata<'_>) -> bool {
            meta.target() == "tandrio::startup"
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut collector = FieldCollector(String::new());
            event.record(&mut collector);
            self.0.lock().unwrap().push((
                *event.metadata().level(),
                event.metadata().target().to_string(),
                collector.0,
            ));
        }
    }

    let capture = StartupCapture::default();
    let mut stderr = Vec::new();
    tracing::subscriber::with_default(capture.clone(), || {
        tandrio::emit_startup_config_diagnostic(&err, false, &mut stderr);
    });
    let stderr_text = String::from_utf8(stderr).unwrap();
    assert_eq!(stderr_text.lines().count(), 1, "{stderr_text}");
    assert!(stderr_text.starts_with(&format!("{}:1:", cfg_path.display())));
    assert!(!stderr_text.contains("sk-secret-sentinel-987654"));

    let events = capture.0.lock().unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, tracing::Level::ERROR);
    assert_eq!(events[0].1, "tandrio::startup");
    assert!(
        events[0].2.contains(&cfg_path.display().to_string()),
        "{:?}",
        events[0].2
    );
    assert!(
        !events[0].2.contains("sk-secret-sentinel-987654"),
        "{:?}",
        events[0].2
    );

    // 3. MissingApiKey keeps standalone guidance for acp == false and emits single safe line for acp == true.
    let mut standalone_missing = Vec::new();
    tandrio::emit_startup_config_diagnostic(
        &ConfigError::MissingApiKey,
        false,
        &mut standalone_missing,
    );
    let standalone_text = String::from_utf8(standalone_missing).unwrap();
    assert!(
        standalone_text.contains("Set TANDRIO_API_KEY"),
        "{standalone_text}"
    );

    let mut acp_missing = Vec::new();
    tandrio::emit_startup_config_diagnostic(&ConfigError::MissingApiKey, true, &mut acp_missing);
    let acp_text = String::from_utf8(acp_missing).unwrap();
    assert_eq!(acp_text.lines().count(), 1, "{acp_text}");
    assert!(!acp_text.contains("Set TANDRIO_API_KEY"), "{acp_text}");
    assert!(
        !acp_text.contains("Example ~/.tandrio/config.toml:"),
        "{acp_text}"
    );

    // 4. Sanitizer strips quotes, URL userinfo, Bearer/sk- tokens, key assignments, and multiline excerpts.
    let dirty = "TOML parse error at line 2, column 11\n  |\n2 | api_key = \"sk-secret-sentinel-987654\"\n  |           ^\ninvalid value: string \"literal-secret\" with Bearer my-bearer-tok at https://alice:hunter2@api.example.com/v1?api_key=qsecret\nexpected `\"`";
    let clean = tandrio::sanitize_config_diagnostic(dirty);
    assert!(!clean.contains('\n'), "{clean}");
    assert!(!clean.contains("sk-secret-sentinel-987654"), "{clean}");
    assert!(!clean.contains("literal-secret"), "{clean}");
    assert!(!clean.contains("my-bearer-tok"), "{clean}");
    assert!(!clean.contains("hunter2"), "{clean}");
    assert!(!clean.contains("qsecret"), "{clean}");
    assert!(!clean.contains("2 |"), "{clean}");
    assert!(clean.contains("expected `\"`"), "{clean}");
}

#[test]
fn post_merge_validation_locates_toml_field_env_cli_and_combined_origins() {
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_tandrio");

    // 1. File `base_url` on line 4 -> `{path}:4:{col}:` and redacts URL credentials in stderr.
    let home1 = tempfile::tempdir().unwrap();
    let path1 = config_path(home1.path());
    std::fs::create_dir_all(path1.parent().unwrap()).unwrap();
    std::fs::write(
        &path1,
        concat!(
            "# line 1\n",
            "api_key = \"sk-valid\"\n",
            "model = \"gpt-5\"\n",
            "base_url = \"ftp://alice:cli-url-sentinel-111@bad.example/v1\"\n",
        ),
    )
    .unwrap();
    let out1 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home1.path())
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio");
    assert_eq!(out1.status.code(), Some(2));
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        stderr1.starts_with(&format!("{}:4:1: ", path1.display())),
        "{stderr1}"
    );
    assert!(!stderr1.contains("cli-url-sentinel-111"), "{stderr1}");

    // 2. `TANDRIO_BASE_URL` overrides file `base_url` -> `env TANDRIO_BASE_URL`.
    let home2 = tempfile::tempdir().unwrap();
    let path2 = config_path(home2.path());
    std::fs::create_dir_all(path2.parent().unwrap()).unwrap();
    std::fs::write(
        &path2,
        "api_key = \"sk-valid\"\nbase_url = \"https://good.example/v1\"\n",
    )
    .unwrap();
    let out2 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home2.path())
        .env(
            "TANDRIO_BASE_URL",
            "ftp://bob:env-sentinel-222@bad.example/v1",
        )
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio");
    assert_eq!(out2.status.code(), Some(2));
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(stderr2.starts_with("env TANDRIO_BASE_URL: "), "{stderr2}");
    assert!(!stderr2.contains(&path2.display().to_string()), "{stderr2}");
    assert!(!stderr2.contains("env-sentinel-222"), "{stderr2}");

    // 3. `--api bogus` -> `cli --api`.
    let out3 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home2.path())
        .args(["-p", "hi", "--api", "bogus"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio");
    assert_eq!(out3.status.code(), Some(2));
    let stderr3 = String::from_utf8_lossy(&out3.stderr);
    assert!(stderr3.starts_with("cli --api: "), "{stderr3}");

    // 4. Valid TOML `providers` + `--model nonexistent/foo` -> merged citing `cli --model` and `{path}:{line}:{col}`.
    let home4 = tempfile::tempdir().unwrap();
    let path4 = config_path(home4.path());
    std::fs::create_dir_all(path4.parent().unwrap()).unwrap();
    std::fs::write(
        &path4,
        concat!(
            "# line 1\n",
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
    let out4 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home4.path())
        .args(["-p", "hi", "--model", "nonexistent/foo"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio");
    assert_eq!(out4.status.code(), Some(2));
    let stderr4 = String::from_utf8_lossy(&out4.stderr);
    assert!(stderr4.contains("cli --model"), "{stderr4}");
    assert!(
        stderr4.contains(&format!("{}:2:", path4.display())),
        "{stderr4}"
    );

    // 5. Invalid `[acp]` field in ACP startup -> `{path}:{line}:{col}`.
    let acp_home = tempfile::tempdir().unwrap();
    let acp_path = config_path(acp_home.path());
    std::fs::create_dir_all(acp_path.parent().unwrap()).unwrap();
    std::fs::write(
        &acp_path,
        concat!(
            "auth = \"none\"\n",
            "\n",
            "[acp.limits]\n",
            "frame_bytes = 0\n",
        ),
    )
    .unwrap();
    let out5 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", acp_home.path())
        .args(["--acp", "--acp-state-dir"])
        .arg(acp_home.path())
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio acp");
    assert_eq!(out5.status.code(), Some(2));
    let stderr5 = String::from_utf8_lossy(&out5.stderr);
    assert!(
        stderr5.starts_with(&format!("{}:4:1: ", acp_path.display())),
        "{stderr5}"
    );

    // 6. Error values containing credential sentinels (bad header, bad models_url, URL user:pass) are redacted,
    //    and file-configured `auth = "api_key"` without TANDRIO_API_KEY reports merged origin.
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
    let out6 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home6.path())
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio bad header");
    assert_eq!(out6.status.code(), Some(2));
    let stderr6 = String::from_utf8_lossy(&out6.stderr);
    assert!(
        stderr6.starts_with(&format!("{}:3:", path6.display())),
        "{stderr6}"
    );
    assert!(!stderr6.contains("sk-hdr-sentinel-666"), "{stderr6}");
    assert!(!stderr6.contains("sk-hdr-val-777"), "{stderr6}");

    std::fs::write(&path6, "model = \"gpt-5\"\nauth = \"api_key\"\n").unwrap();
    let out7 = Command::new(bin)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home6.path())
        .args(["-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio missing key");
    assert_eq!(out7.status.code(), Some(2));
    let stderr7 = String::from_utf8_lossy(&out7.stderr);
    assert!(
        stderr7.contains(&format!("{}:2:1", path6.display())),
        "{stderr7}"
    );
    assert!(stderr7.contains("env TANDRIO_API_KEY"), "{stderr7}");
}

#[test]
fn cli_version_and_flag_conflicts_for_provider_and_login_state_dir() {
    use std::process::{Command, Stdio};

    let bin = env!("CARGO_BIN_EXE_tandrio");
    let ver = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio --version");
    assert_eq!(ver.status.code(), Some(0));
    let ver_stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(ver_stdout.contains("tandrio"), "{ver_stdout}");

    let provider_err = Command::new(bin)
        .args(["--provider", "openai", "-p", "hi"])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio --provider");
    assert_eq!(provider_err.status.code(), Some(2));
    let provider_stderr = String::from_utf8_lossy(&provider_err.stderr);
    assert!(
        provider_stderr.contains("--provider") && provider_stderr.contains("--acp-login"),
        "{provider_stderr}"
    );

    let login_state_err = Command::new(bin)
        .args([
            "--acp-login",
            "--acp-state-dir",
            "/tmp/x",
            "--provider",
            "a",
            "--config",
            "c.toml",
        ])
        .stdin(Stdio::null())
        .output()
        .expect("spawn tandrio --acp-login --acp-state-dir");
    assert_eq!(login_state_err.status.code(), Some(2));
    let login_state_stderr = String::from_utf8_lossy(&login_state_err.stderr);
    assert!(
        login_state_stderr.contains("--acp-state-dir"),
        "{login_state_stderr}"
    );
}

#[test]
fn tandrio_home_resolves_config_and_resume_consistently() {
    let home = tempfile::tempdir().unwrap();
    let custom_tandrio_home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();

    std::fs::create_dir_all(home.path().join(".tandrio")).unwrap();
    std::fs::write(
        home.path().join(".tandrio").join("config.toml"),
        "model = \"wrong-model\"\nauth = \"none\"\n",
    )
    .unwrap();
    std::fs::write(
        custom_tandrio_home.path().join("config.toml"),
        "model = \"gpt-5\"\nauth = \"none\"\n",
    )
    .unwrap();

    let env = EnvSnapshot {
        tandrio_home: Some(custom_tandrio_home.path().to_path_buf()),
        ..Default::default()
    };
    let cfg = load_startup_config(&empty_cli(), &env, Some(home.path())).unwrap();
    assert_eq!(cfg.model, "gpt-5");

    let sessions_dir = custom_tandrio_home
        .path()
        .join("sessions")
        .join(chat::cwd_hash(cwd.path()).unwrap());
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let session_path = sessions_dir.join("17000000-0000-7000-8000-000000000001.jsonl");
    std::fs::write(
        &session_path,
        "{\"schema_version\":2}\n{\"type\":\"user\",\"content\":\"hello\"}\n",
    )
    .unwrap();

    let resumed = tandrio::lookup_resume_path_in_tandrio_dir(
        Some(custom_tandrio_home.path()),
        cwd.path(),
        &Some(None),
    )
    .unwrap();
    assert_eq!(resumed, Some(session_path));
}

#[test]
fn config_warnings_surface_unknown_keys_out_of_range_and_invalid_env() {
    let env = EnvSnapshot {
        auto_compact_threshold_percent: Some(200),
        warnings: vec!["ignoring invalid TANDRIO_CONTEXT_WINDOW: expected positive integer".into()],
        ..Default::default()
    };
    let toml = r#"
model = "gpt-5"
auth = "none"
my_unknown_secret_key = "super-secret-value-999"
auto_compact_threshold_percent = 150
theme = "bogus"
"#;
    let cfg = load_config(&empty_cli(), &env, Some(toml)).unwrap();
    assert_eq!(
        cfg.auto_compact_threshold_percent,
        sampler::DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT
    );
    let joined = cfg.catalog.warnings.join("\n");
    assert!(joined.contains("my_unknown_secret_key"), "{joined}");
    assert!(!joined.contains("super-secret-value-999"), "{joined}");
    assert!(
        joined.contains("auto_compact_threshold_percent"),
        "{joined}"
    );
    assert!(joined.contains("invalid theme"), "{joined}");
    assert!(joined.contains("TANDRIO_CONTEXT_WINDOW"), "{joined}");
    assert!(
        joined.contains("TANDRIO_AUTO_COMPACT_THRESHOLD"),
        "{joined}"
    );
}
