use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent::AgentDefinition;
use chat::ChatStateHandle;
use clap::Parser;
use mcp::{fixture_server_bin, McpServerStatus};
use protocol::{ConversationResponse, ProviderScope, ToolCall};
use sampler::{derive_provider_scope, scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{
    AgentHost, FollowUpRoute, SamplerConfig, SessionCommand, SessionHandle, SessionWiring,
    TurnOutcome,
};
use tandrio::{
    handle_clear, load_config, load_config_with_dir, run_session_ui_with_input_options,
    session_wiring_from_app_config, write_config_atomic, ApiBackend, AuthScheme, Cli, EnvSnapshot,
    FollowUpBehavior, HeadlessPermission, InputEvent, InteractivePermission, RunEditCards,
    SessionUiOptions, ShowTimestamps, ThemePreference,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

const SPEC_TOML: &str = r#"
api_key = "k"

[mcp_servers.files]
command = "node"
args = ["/absolute/path/server.js"]
cwd = "/absolute/path/workspace"
enabled = true
startup_timeout_sec = 10
tool_timeout_sec = 60
env = { MODE = "readonly" }
env_vars = ["FILES_TOKEN"]

[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
enabled = true
bearer_token_env_var = "DOCS_TOKEN"
headers = { "X-Tenant" = "example" }
startup_timeout_sec = 10
tool_timeout_sec = 60

[[permission.rules]]
tool = "mcp"
pattern = "docs__search"
action = "allow"
"#;

fn empty_cli() -> Cli {
    Cli::try_parse_from(["tandrio"]).unwrap()
}

fn key_env() -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
}

fn unused_sampler_config() -> SamplerConfig {
    SamplerConfig {
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("k".into()),
        model: "grok-4".into(),
        api_backend: ApiBackend::ChatCompletions,
        auth_scheme: AuthScheme::Bearer,
        headers: Vec::new(),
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
        include_stream_options: true,
        accepts_images: true,
        generation: 0,
        provider_scope: derive_provider_scope(
            ApiBackend::ChatCompletions,
            None,
            "grok-4",
            "https://example.invalid/v1",
        )
        .unwrap(),
    }
}

fn write_resume_jsonl(path: &Path) {
    std::fs::write(path, "{\"type\":\"system\",\"content\":\"sys\"}\n").unwrap();
}

fn leak_tempdir() -> PathBuf {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_path_buf();
    std::mem::forget(dir);
    path
}

fn fixture_toml(log: &Path, secret: Option<&str>) -> String {
    let bin = fixture_server_bin().display().to_string();
    let log = log.display();
    let extra_env = secret
        .map(|value| format!(", TOKEN = \"{value}\""))
        .unwrap_or_default();
    format!(
        r#"
api_key = "k"

[mcp_servers.docs]
command = "{bin}"
args = []
enabled = true
startup_timeout_sec = 5
tool_timeout_sec = 5
env = {{ CALL_LOG = "{log}", FIXTURE_MODE = "normal"{extra_env} }}
"#
    )
}

fn count_log(path: &Path, name: &str) -> usize {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| *line == name)
        .count()
}

async fn wait_until(pred: impl Fn() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while !pred() {
        if tokio::time::Instant::now() >= deadline {
            panic!("timed out waiting for MCP condition");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn wiring_from_toml(file: &str, cwd: &Path) -> SessionWiring {
    let cfg = load_config(&empty_cli(), &key_env(), Some(file)).unwrap();
    session_wiring_from_app_config(
        &cfg,
        cwd,
        ProviderScope::new(ApiBackend::ChatCompletions, "caller-scope", "grok-4"),
    )
    .unwrap()
}

async fn spawn_host(cwd: PathBuf, wiring: SessionWiring, resume: Option<PathBuf>) -> SessionHandle {
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::Events(vec![
        SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("ok", vec![]),
        },
    ])]);
    if let Some(path) = resume {
        AgentHost::new_session_with_max_turns(
            cwd,
            AgentDefinition::builtin(),
            unused_sampler_config(),
            Arc::new(HeadlessPermission::new(false)),
            Some(path),
            None,
            wiring,
        )
        .await
        .expect("spawn session")
    } else {
        let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
            .await
            .unwrap();
        AgentHost::new_session_with_handles(
            cwd,
            AgentDefinition::builtin(),
            sampler,
            chat,
            Arc::new(HeadlessPermission::new(false)),
            wiring,
        )
    }
}

#[test]
fn spec_toml_example_parses_files_and_docs() {
    let cfg = load_config(&empty_cli(), &EnvSnapshot::default(), Some(SPEC_TOML)).unwrap();
    assert!(cfg.mcp_servers.contains_key("files"));
    assert!(cfg.mcp_servers.contains_key("docs"));
    assert!(cfg.mcp_diagnostics.is_empty());
    let files = &cfg.mcp_servers["files"];
    assert_eq!(files.command.as_deref(), Some("node"));
    assert_eq!(files.args, vec!["/absolute/path/server.js"]);
    let docs = &cfg.mcp_servers["docs"];
    assert_eq!(docs.url.as_deref(), Some("https://mcp.example.com/mcp"));
    assert_eq!(docs.bearer_token_env_var.as_deref(), Some("DOCS_TOKEN"));
}

#[test]
fn mixed_valid_and_invalid_keeps_docs_and_diagnoses_broken() {
    let file = r#"
api_key = "k"

[mcp_servers.docs]
url = "https://mcp.example.com/mcp"

[mcp_servers.broken]
enabled = true
"#;
    let cfg = load_config(&empty_cli(), &key_env(), Some(file)).unwrap();
    assert!(cfg.mcp_servers.contains_key("docs"));
    assert!(!cfg.mcp_servers.contains_key("broken"));
    assert_eq!(cfg.mcp_diagnostics.len(), 1);
    assert_eq!(cfg.mcp_diagnostics[0].server, "broken");
    assert_eq!(cfg.mcp_diagnostics[0].field, "command");
    assert!(cfg.mcp_diagnostics[0]
        .error
        .contains("must set command or url"));
}

#[test]
fn unknown_and_conflict_fields_are_diagnosed_not_silently_ignored() {
    let unknown = r#"
api_key = "k"

[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
oauth = true
"#;
    let cfg = load_config(&empty_cli(), &key_env(), Some(unknown)).unwrap();
    assert!(cfg.mcp_servers.is_empty());
    assert_eq!(cfg.mcp_diagnostics[0].server, "docs");
    assert_eq!(cfg.mcp_diagnostics[0].field, "oauth");

    let conflict = r#"
api_key = "k"

[mcp_servers.docs]
command = "node"
url = "https://mcp.example.com/mcp"
"#;
    let cfg = load_config(&empty_cli(), &key_env(), Some(conflict)).unwrap();
    assert!(cfg.mcp_servers.is_empty());
    assert_eq!(cfg.mcp_diagnostics[0].server, "docs");
    assert!(
        cfg.mcp_diagnostics[0]
            .error
            .contains("both command and url"),
        "{:?}",
        cfg.mcp_diagnostics[0]
    );
}

#[test]
fn relative_cwd_resolves_against_config_dir() {
    let dir = tempfile::tempdir().unwrap();
    let file = r#"
api_key = "k"

[mcp_servers.docs]
command = "node"
cwd = "workspace"
"#;
    let cfg = load_config_with_dir(&empty_cli(), &key_env(), Some(file), Some(dir.path())).unwrap();
    assert_eq!(
        cfg.mcp_servers["docs"].cwd.as_deref(),
        Some(dir.path().join("workspace").as_path())
    );
}

#[test]
fn secrets_are_redacted_from_debug_and_diagnostics() {
    let secret = "SUPERSECRETTOKEN";
    let file = format!(
        r#"
api_key = "k"

[mcp_servers.docs]
url = "https://mcp.example.com/mcp?token={secret}"
headers = {{ Authorization = "Bearer {secret}" }}
env = {{ TOKEN = "{secret}" }}
"#
    );
    let cfg = load_config(&empty_cli(), &key_env(), Some(&file)).unwrap();
    let debug = format!("{cfg:?}");
    assert!(
        !debug.contains(secret),
        "AppConfig Debug leaked secret: {debug}"
    );
    let server_debug = format!("{:?}", cfg.mcp_servers["docs"]);
    assert!(
        !server_debug.contains(secret),
        "McpServerConfig Debug leaked secret: {server_debug}"
    );
    for diagnostic in &cfg.mcp_diagnostics {
        assert!(
            !diagnostic.error.contains(secret),
            "diagnostic leaked secret: {diagnostic:?}"
        );
    }
}

#[tokio::test]
async fn no_config_status_is_empty_and_spawn_count_is_zero() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let wiring = session_wiring_from_app_config(
        &load_config(&empty_cli(), &key_env(), None).unwrap(),
        &cwd,
        ProviderScope::new(ApiBackend::ChatCompletions, "caller-scope", "grok-4"),
    )
    .unwrap();
    assert!(wiring.mcp_servers.is_empty());
    let handle = spawn_host(cwd.clone(), wiring, None).await;
    let status = handle.mcp_status();
    assert!(status.is_empty(), "{status:?}");
    assert!(handle.mcp_snapshot().is_none());
    assert!(!log.exists());
    assert_eq!(count_log(&log, "spawn"), 0);
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn configured_session_status_is_connecting_ready_or_failed_before_prompt() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    assert_eq!(wiring.mcp_servers.len(), 1);
    let handle = spawn_host(cwd, wiring, None).await;
    let status = handle.mcp_status();
    assert_eq!(status.len(), 1, "{status:?}");
    assert!(
        matches!(
            status[0].status,
            McpServerStatus::Connecting | McpServerStatus::Ready | McpServerStatus::Failed
        ),
        "{status:?}"
    );
    assert_eq!(status[0].name, "docs");
    handle.send(SessionCommand::Shutdown);
}

async fn assert_spawn_and_list(handle: &SessionHandle, log: &Path) {
    wait_until(|| {
        handle
            .mcp_status()
            .iter()
            .any(|server| server.status == McpServerStatus::Ready)
    })
    .await;
    assert!(
        count_log(log, "spawn") >= 1,
        "spawn log: {}",
        std::fs::read_to_string(log).unwrap_or_default()
    );
    assert!(
        count_log(log, "list") >= 2,
        "list log: {}",
        std::fs::read_to_string(log).unwrap_or_default()
    );
}

#[tokio::test]
async fn headless_new_wires_mcp_and_spawns_fixture() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let handle = spawn_host(cwd, wiring, None).await;
    assert_spawn_and_list(&handle, &log).await;
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn headless_resume_wires_mcp_and_spawns_fixture() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let resume = cwd.join("session.jsonl");
    write_resume_jsonl(&resume);
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let handle = spawn_host(cwd, wiring, Some(resume)).await;
    assert_spawn_and_list(&handle, &log).await;
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn interactive_new_wires_mcp_and_spawns_fixture() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let resume = cwd.join("session.jsonl");
    write_resume_jsonl(&resume);
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let (permission, asks) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let ui = tokio::spawn(run_session_ui_with_input_options(
        cwd,
        AgentDefinition::builtin(),
        unused_sampler_config(),
        permission,
        asks,
        SessionUiOptions {
            resume_path: Some(resume),
            first_prompt: None,
            max_turns: None,
            wiring,
            config_path: None,
            follow_up_behavior: FollowUpBehavior::Queue,
            theme: ThemePreference::Oscura,
            run_edit_cards: RunEditCards::Expanded,
            show_timestamps: ShowTimestamps::On,
            provider_catalog: None,
            endpoint_override_notice: None,
            endpoint_inputs: tandrio::ProcessEndpointInputs::default(),
        },
        Some(input_rx),
    ));
    wait_until(|| count_log(&log, "spawn") >= 1 && count_log(&log, "list") >= 2).await;
    let _ = input_tx.send(InputEvent::Line("/exit".into()));
    let code = timeout(Duration::from_secs(8), ui)
        .await
        .expect("ui timed out")
        .expect("ui join");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn interactive_resume_wires_mcp_and_spawns_fixture() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let resume = cwd.join("session.jsonl");
    write_resume_jsonl(&resume);
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let (permission, asks) = InteractivePermission::pair();
    let (input_tx, input_rx) = mpsc::unbounded_channel();
    let ui = tokio::spawn(run_session_ui_with_input_options(
        cwd,
        AgentDefinition::builtin(),
        unused_sampler_config(),
        permission,
        asks,
        SessionUiOptions {
            resume_path: Some(resume),
            first_prompt: None,
            max_turns: None,
            wiring,
            config_path: None,
            follow_up_behavior: FollowUpBehavior::Queue,
            theme: ThemePreference::Oscura,
            run_edit_cards: RunEditCards::Expanded,
            show_timestamps: ShowTimestamps::On,
            provider_catalog: None,
            endpoint_override_notice: None,
            endpoint_inputs: tandrio::ProcessEndpointInputs::default(),
        },
        Some(input_rx),
    ));
    wait_until(|| count_log(&log, "spawn") >= 1 && count_log(&log, "list") >= 2).await;
    let _ = input_tx.send(InputEvent::Line("/mcp".into()));
    let _ = input_tx.send(InputEvent::Line("/exit".into()));
    let code = timeout(Duration::from_secs(8), ui)
        .await
        .expect("ui timed out")
        .expect("ui join");
    assert_eq!(code, 0);
}

#[tokio::test]
async fn clear_factory_keeps_mcp_wiring_and_respawns() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let resume = cwd.join("session.jsonl");
    write_resume_jsonl(&resume);
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let handle = spawn_host(cwd.clone(), wiring.clone(), Some(resume.clone())).await;
    assert_spawn_and_list(&handle, &log).await;
    let spawned_before = count_log(&log, "spawn");
    let next_resume = cwd.join("cleared.jsonl");
    write_resume_jsonl(&next_resume);
    let next_cwd = handle.cwd();
    let (new_handle, _events) = handle_clear(&handle, false, {
        let wiring = wiring.clone();
        move || {
            AgentHost::new_session_with_max_turns(
                next_cwd,
                AgentDefinition::builtin(),
                unused_sampler_config(),
                Arc::new(HeadlessPermission::new(false)),
                Some(next_resume),
                None,
                wiring,
            )
        }
    })
    .await
    .expect("clear factory");
    assert_spawn_and_list(&new_handle, &log).await;
    assert!(
        count_log(&log, "spawn") > spawned_before,
        "clear must spawn a new MCP process"
    );
    new_handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn secrets_do_not_appear_in_status_error_or_persist() {
    let secret = "SUPERSECRETTOKEN";
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let wiring = wiring_from_toml(&fixture_toml(&log, Some(secret)), &cwd);
    let handle = spawn_host(cwd.clone(), wiring, None).await;
    wait_until(|| !handle.mcp_status().is_empty()).await;
    let status = handle.mcp_status();
    let status_debug = format!("{status:?}");
    assert!(!status_debug.contains(secret), "{status_debug}");
    for server in &status {
        if let Some(error) = &server.last_error {
            assert!(!error.contains(secret), "{error}");
        }
    }
    let persist = std::fs::read_to_string(handle.session_path()).unwrap_or_default();
    assert!(!persist.contains(secret), "{persist}");
    handle.send(SessionCommand::Shutdown);
}

#[tokio::test]
async fn ask_without_input_returns_error_and_does_not_call_tool() {
    let cwd = leak_tempdir();
    let log = cwd.join("calls.log");
    let wiring = wiring_from_toml(&fixture_toml(&log, None), &cwd);
    let (sampler, _) = scripted_handle(vec![
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "docs__echo".into(),
                    arguments: "{}".into(),
                }],
            ),
        }]),
        ScriptedResponse::Events(vec![SamplingEvent::Completed {
            request_id: String::new(),
            response: ConversationResponse::assistant("done", vec![]),
        }]),
    ]);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd,
        AgentDefinition::builtin(),
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(false)),
        wiring,
    );
    wait_until(|| {
        handle
            .mcp_status()
            .iter()
            .any(|server| server.status == McpServerStatus::Ready)
    })
    .await;
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "call echo".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    let outcome = timeout(Duration::from_secs(8), rx)
        .await
        .expect("prompt timed out")
        .expect("prompt dropped");
    assert!(
        matches!(
            outcome,
            TurnOutcome::Completed { .. }
                | TurnOutcome::Error { .. }
                | TurnOutcome::Cancelled
                | TurnOutcome::PermissionDenied
        ),
        "Ask without stdin must fail the tool without hanging: {outcome:?}"
    );
    assert_eq!(
        count_log(&log, "echo"),
        0,
        "Ask without input must not invoke MCP: {}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    handle.send(SessionCommand::Shutdown);
}

#[test]
fn personal_config_only_is_loaded_from_home() {
    let home = tempfile::tempdir().unwrap();
    let path = tandrio::config_path(home.path());
    write_config_atomic(
        &path,
        r#"
api_key = "k"
[mcp_servers.docs]
url = "https://mcp.example.com/mcp"
"#,
        true,
    )
    .unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    let cfg = load_config_with_dir(
        &empty_cli(),
        &EnvSnapshot::default(),
        Some(&raw),
        path.parent(),
    )
    .unwrap();
    assert!(cfg.mcp_servers.contains_key("docs"));
}

#[test]
fn empty_mcp_map_is_default() {
    let cfg = load_config(&empty_cli(), &key_env(), None).unwrap();
    assert!(cfg.mcp_servers.is_empty());
    assert!(cfg.mcp_diagnostics.is_empty());
}
