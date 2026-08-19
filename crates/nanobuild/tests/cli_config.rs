use std::path::PathBuf;

use clap::Parser;
use nanobuild::{
    launch_plan, load_config, resolve_resume_path, run, write_config_atomic, ApiBackend,
    AuthScheme, Cli, ConfigError, EnvSnapshot, ResumeError,
};

fn empty_cli() -> Cli {
    Cli::try_parse_from(["nanobuild"]).unwrap()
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
fn cli_parses_print_yes_continue_api() {
    let c = Cli::try_parse_from([
        "nanobuild",
        "-p",
        "--yes",
        "--continue",
        "--api",
        "messages",
        "hello",
    ])
    .unwrap();
    assert!(c.print && c.yes && c.r#continue);
    assert_eq!(c.api.as_deref(), Some("messages"));
    assert_eq!(c.prompt.as_deref(), Some("hello"));
}

#[test]
fn cli_parses_max_turns() {
    let c = Cli::try_parse_from(["nanobuild", "-p", "--max-turns", "3", "hello"]).unwrap();
    assert_eq!(c.max_turns, Some(3));
    assert!(Cli::try_parse_from(["nanobuild", "--max-turns", "0"]).is_err());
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
    };
    let mut cli = empty_cli();
    cli.model = Some("cli-model".into());
    let cfg = load_config(&cli, &env, Some(file)).unwrap();
    assert_eq!(cfg.api, ApiBackend::Responses);
    assert_eq!(cfg.api_key, "env-key");
    assert_eq!(cfg.base_url, "https://env.example/v1");
    assert_eq!(cfg.model, "cli-model");
    assert_eq!(cfg.auth, AuthScheme::Bearer);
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
fn launch_plan_continue_without_print_still_sets_resume_path() {
    let mut cli = empty_cli();
    cli.r#continue = true;
    cli.print = false;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(!plan.print);
    assert_eq!(plan.resume_path, Some(p));
}

#[test]
fn launch_plan_continue_with_print_shares_same_resume_path() {
    let mut cli = empty_cli();
    cli.r#continue = true;
    cli.print = true;
    let p = PathBuf::from("/tmp/sess.jsonl");
    let plan = launch_plan(&cli, Some(p.clone())).unwrap();
    assert!(plan.print);
    assert_eq!(plan.resume_path, Some(p));
}
