use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chat::ChatStateHandle;
use clap::Parser;
use protocol::{ApiBackend, ConversationItem, ConversationResponse, ProviderScope};
use sampler::{scripted_handle, SamplingEvent, ScriptedResponse};
use shell::{AgentHost, FollowUpRoute, SessionCommand, SessionHandle, TurnOutcome};
use skills::{SkillDiagnosticKind, MAX_SKILL_DEPTH};
use tandrio::{
    load_config, session_wiring_from_app_config, Cli, EnvSnapshot, HeadlessPermission, SkillsConfig,
};
use tokio::time::timeout;

fn empty_cli() -> Cli {
    Cli::try_parse_from(["tandrio"]).unwrap()
}

fn key_env() -> EnvSnapshot {
    EnvSnapshot {
        api_key: Some("test-key".into()),
        ..Default::default()
    }
}

fn write_skill(dir: &Path, name: &str, frontmatter: &str, body: &str) {
    let skill_dir = dir.join(".tandrio").join("skills").join(name);
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("---\n{frontmatter}\n---\n{body}\n"),
    )
    .unwrap();
}

fn wiring_from_toml(file: Option<&str>, cwd: &Path) -> shell::SessionWiring {
    let cfg = load_config(&empty_cli(), &key_env(), file).unwrap();
    session_wiring_from_app_config(
        &cfg,
        cwd,
        ProviderScope::new(ApiBackend::ChatCompletions, "caller-scope", "gpt-5"),
    )
    .unwrap()
}

async fn spawn_host(
    cwd: PathBuf,
    wiring: shell::SessionWiring,
    scripts: Vec<ScriptedResponse>,
) -> SessionHandle {
    let (sampler, _) = scripted_handle(scripts);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    AgentHost::new_session_with_handles(
        cwd,
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(false)),
        wiring,
    )
}

fn completed(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    }])
}

fn tool_names(handle: &SessionHandle) -> Vec<String> {
    let mut names: Vec<String> = handle
        .tool_definitions()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    names.sort();
    names
}

/// Builtins registered without `load_skill`. `ask_user` is part of this set.
fn builtin_tool_names() -> Vec<String> {
    [
        "ask_user",
        "bash",
        "edit_file",
        "get_task_output",
        "grep",
        "kill_task",
        "list_dir",
        "read_file",
        "todo_write",
        "tool_call",
        "tool_search",
        "write_file",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

fn assert_builtin_tools(handle: &SessionHandle) {
    assert_eq!(tool_names(handle), builtin_tool_names());
}

fn has_load_skill(handle: &SessionHandle) -> bool {
    handle
        .tool_definitions()
        .iter()
        .any(|spec| spec.name == "load_skill")
}

#[test]
fn skills_config_parses_from_toml() {
    let cfg = load_config(
        &empty_cli(),
        &key_env(),
        Some(
            r#"
api_key = "k"
[skills]
enabled = false
paths = ["~/team-skills"]
ignore = ["/tmp/legacy"]
disabled = ["deploy"]
"#,
        ),
    )
    .unwrap();
    assert!(!cfg.skills.enabled);
    assert_eq!(cfg.skills.paths, vec!["~/team-skills"]);
    assert_eq!(cfg.skills.ignore, vec!["/tmp/legacy"]);
    assert_eq!(cfg.skills.disabled, vec!["deploy"]);
}

#[test]
fn skills_config_defaults_enabled() {
    let cfg = load_config(&empty_cli(), &key_env(), Some("api_key = \"k\"")).unwrap();
    assert_eq!(
        cfg.skills,
        SkillsConfig {
            enabled: true,
            paths: Vec::new(),
            ignore: Vec::new(),
            disabled: Vec::new(),
        }
    );
}

#[tokio::test]
async fn no_skill_dir_keeps_eight_builtins_without_load_skill() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let handle = spawn_host(
        cwd,
        wiring_from_toml(None, Path::new("/")),
        vec![completed("ok")],
    )
    .await;
    assert_builtin_tools(&handle);
    assert!(!has_load_skill(&handle));
    assert!(handle.skills_status().is_empty());
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn model_invocable_skill_registers_load_skill() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "Read the diff in $ARGUMENTS.",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    assert!(has_load_skill(&handle), "{:?}", tool_names(&handle));
    let mut with_skill = builtin_tool_names();
    with_skill.push("load_skill".into());
    with_skill.sort();
    assert_eq!(tool_names(&handle), with_skill);
    let names: Vec<_> = handle
        .skills_status()
        .into_iter()
        .map(|skill| skill.name)
        .collect();
    assert_eq!(names, vec!["review"]);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn enabled_false_registers_neither_entry() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "SECRET_BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(
            Some(
                r#"
api_key = "k"
[skills]
enabled = false
"#,
            ),
            &cwd,
        ),
        vec![completed("ok")],
    )
    .await;
    assert_builtin_tools(&handle);
    assert!(!has_load_skill(&handle));
    assert!(handle.skills_status().is_empty());
    let submitted = handle.submit_skill("review".into(), String::new(), "/skill review".into());
    let outcome = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("skill completion")
        .expect("oneshot");
    assert!(matches!(outcome, Err(_) | Ok(TurnOutcome::Error { .. })));
    let items = handle.items().await.unwrap();
    assert!(
        items
            .iter()
            .all(|item| !matches!(item, ConversationItem::User(_))),
        "{items:?}"
    );
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn user_only_skill_does_not_register_load_skill() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "silent",
        "name: silent\ndescription: User only.\nuser-invocable: true\ndisable-model-invocation: true",
        "USER_ONLY_BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    assert_builtin_tools(&handle);
    assert!(!has_load_skill(&handle));
    let status = handle.skills_status();
    assert_eq!(status.len(), 1);
    assert!(status[0].user_invocable);
    assert!(status[0].disable_model_invocation);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn unknown_skill_does_not_sample_or_persist_body() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let handle = spawn_host(
        cwd,
        wiring_from_toml(None, Path::new("/")),
        vec![completed("should-not-run")],
    )
    .await;
    let submitted = handle.submit_skill("missing".into(), "args".into(), "/missing args".into());
    let outcome = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("skill completion")
        .expect("oneshot");
    assert!(
        matches!(outcome, Ok(TurnOutcome::Error { .. })),
        "{outcome:?}"
    );
    let items = handle.items().await.unwrap();
    assert!(
        items
            .iter()
            .all(|item| !matches!(item, ConversationItem::User(_))),
        "{items:?}"
    );
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn user_skill_persists_original_input_and_expanded_body() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "Scope: $ARGUMENTS",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("done")],
    )
    .await;
    let original = "/skill review a  \"b c\"";
    let submitted = handle.submit_skill("review".into(), "a  \"b c\"".into(), original.into());
    let outcome = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("skill completion")
        .expect("oneshot")
        .expect("turn");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let items = handle.items().await.unwrap();
    let user = items
        .iter()
        .find_map(|item| match item {
            ConversationItem::User(user) => Some(user),
            _ => None,
        })
        .expect("user item");
    assert_eq!(
        user.skill_invocation.as_ref().unwrap().original_input,
        original
    );
    assert!(
        user.content.contains("Scope: a  \"b c\""),
        "{}",
        user.content
    );
    assert_ne!(user.content, original);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn list_and_reload_do_not_create_user_items() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    let before = handle.items().await.unwrap().len();
    assert!(!handle.skills_status().is_empty());
    let submitted = handle.submit_skills_reload();
    timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("reload")
        .expect("oneshot")
        .expect("reload ok");
    assert_eq!(handle.items().await.unwrap().len(), before);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn reload_busy_while_turn_running() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(false)),
        wiring_from_toml(None, &cwd),
    );
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let mut events = handle.subscribe().unwrap();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "hang".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(shell::SessionEvent::StreamStarted)
                | Some(shell::SessionEvent::TurnPreparing { .. })
                | Some(shell::SessionEvent::PromptQueueState {
                    running_prompt_id: Some(_),
                    ..
                }) => break,
                Some(_) => {}
                None => panic!("session events closed"),
            }
        }
    })
    .await
    .expect("turn should start");
    let submitted = handle.submit_skills_reload();
    let result = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("reload receipt")
        .expect("oneshot");
    assert_eq!(result, Err("busy".into()));
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn set_skill_enabled_hides_user_and_model_entry() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    assert!(handle
        .skills_status()
        .iter()
        .any(|s| s.name == "review" && s.enabled));
    let submitted = handle.submit_set_skill_enabled("review".into(), false);
    timeout(Duration::from_secs(5), submitted.completion)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let review = handle
        .skills_status()
        .into_iter()
        .find(|s| s.name == "review")
        .unwrap();
    assert!(!review.enabled);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn set_skill_enabled_busy_during_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let (sampler, _) = scripted_handle(vec![ScriptedResponse::HangUntilCancel]);
    let chat = ChatStateHandle::spawn(cwd.join("session.jsonl"), "sys".into())
        .await
        .unwrap();
    let handle = AgentHost::new_session_with_handles(
        cwd.clone(),
        sampler,
        chat,
        Arc::new(HeadlessPermission::new(false)),
        wiring_from_toml(None, &cwd),
    );
    let (tx, _rx) = tokio::sync::oneshot::channel();
    let mut events = handle.subscribe().unwrap();
    handle.send(SessionCommand::Prompt {
        accepted_to: None,
        client_submission: None,
        prompt_id: "p1".into(),
        text: "hang".into(),
        route: FollowUpRoute::Queue,
        respond_to: tx,
        image_spans: Vec::new(),
    });
    timeout(Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Some(shell::SessionEvent::StreamStarted)
                | Some(shell::SessionEvent::TurnPreparing { .. })
                | Some(shell::SessionEvent::PromptQueueState {
                    running_prompt_id: Some(_),
                    ..
                }) => break,
                Some(_) => {}
                None => panic!("session events closed"),
            }
        }
    })
    .await
    .expect("turn should start");
    let submitted = handle.submit_set_skill_enabled("review".into(), false);
    let result = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("toggle receipt")
        .expect("oneshot");
    assert_eq!(result, Err("busy".into()));
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn reload_adds_and_removes_load_skill() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    assert!(!has_load_skill(&handle));
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let submitted = handle.submit_skills_reload();
    timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("reload")
        .expect("oneshot")
        .expect("reload ok");
    assert!(has_load_skill(&handle), "{:?}", tool_names(&handle));
    std::fs::remove_dir_all(cwd.join(".tandrio")).unwrap();
    let submitted = handle.submit_skills_reload();
    timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("reload")
        .expect("oneshot")
        .expect("reload ok");
    assert!(!has_load_skill(&handle));
    assert_builtin_tools(&handle);
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn disabled_name_does_not_leak_body() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "deploy",
        "name: deploy\ndescription: Deploy the app.",
        "SECRET_DEPLOY_BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(
            Some(
                r#"
api_key = "k"
[skills]
disabled = ["deploy"]
"#,
            ),
            &cwd,
        ),
        vec![completed("ok")],
    )
    .await;
    let status = handle.skills_status();
    assert_eq!(status.len(), 1);
    assert!(!status[0].enabled);
    assert!(!has_load_skill(&handle));
    let submitted = handle.submit_skill("deploy".into(), String::new(), "/skill deploy".into());
    let outcome = timeout(Duration::from_secs(5), submitted.completion)
        .await
        .expect("skill completion")
        .expect("oneshot");
    assert!(
        matches!(outcome, Ok(TurnOutcome::Error { .. })),
        "{outcome:?}"
    );
    let items = handle.items().await.unwrap();
    let encoded = serde_json::to_string(&*items).unwrap();
    assert!(!encoded.contains("SECRET_DEPLOY_BODY"), "{encoded}");
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn discover_limit_failure_is_visible_in_skills_diagnostics() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    let mut dir = cwd.join(".tandrio").join("skills");
    for i in 0..=MAX_SKILL_DEPTH {
        dir = dir.join(format!("d{i}"));
    }
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: deep\ndescription: too deep\n---\nBody.\n",
    )
    .unwrap();
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok")],
    )
    .await;
    assert!(handle.skills_status().is_empty());
    assert!(!has_load_skill(&handle));
    let diagnostics = handle.skills_diagnostics();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.kind == SkillDiagnosticKind::Limit
                && diagnostic.message.to_lowercase().contains("depth")
        }),
        "Limit discover failure must be visible, got {diagnostics:?}"
    );
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn discover_io_failure_is_visible_in_skills_diagnostics() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(
            Some(
                r#"
api_key = "k"
[skills]
paths = ["~/team-skills"]
"#,
            ),
            &cwd,
        ),
        vec![completed("ok")],
    )
    .await;
    assert!(
        handle.skills_status().is_empty(),
        "Io discover failure must not publish a happy catalog: {:?}",
        handle.skills_status()
    );
    assert!(!has_load_skill(&handle));
    let diagnostics = handle.skills_diagnostics();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.kind == SkillDiagnosticKind::Io
                && (diagnostic.message.contains("expand")
                    || diagnostic.message.to_lowercase().contains("home")
                    || diagnostic.message.to_lowercase().contains("io"))
        }),
        "Io discover failure must be visible, got {diagnostics:?}"
    );
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn model_and_user_eligibility_are_independent() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "modelish",
        "name: modelish\ndescription: Model only.\nuser-invocable: false\ndisable-model-invocation: false",
        "MODEL_BODY",
    );
    write_skill(
        &cwd,
        "userish",
        "name: userish\ndescription: User only.\nuser-invocable: true\ndisable-model-invocation: true",
        "USER_BODY",
    );
    let handle = spawn_host(
        cwd.clone(),
        wiring_from_toml(None, &cwd),
        vec![completed("ok"), completed("ok")],
    )
    .await;
    assert!(has_load_skill(&handle));
    let user = handle.submit_skill("modelish".into(), String::new(), "/skill modelish".into());
    let outcome = timeout(Duration::from_secs(5), user.completion)
        .await
        .expect("skill completion")
        .expect("oneshot");
    assert!(
        matches!(outcome, Ok(TurnOutcome::Error { .. })),
        "{outcome:?}"
    );
    let user = handle.submit_skill("userish".into(), String::new(), "/userish".into());
    let outcome = timeout(Duration::from_secs(5), user.completion)
        .await
        .expect("skill completion")
        .expect("oneshot")
        .expect("turn");
    assert!(
        matches!(outcome, TurnOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let items = handle.items().await.unwrap();
    let encoded = serde_json::to_string(&*items).unwrap();
    assert!(encoded.contains("USER_BODY"), "{encoded}");
    assert!(!encoded.contains("MODEL_BODY"), "{encoded}");
    assert!(handle.retire().await.unwrap().is_clean());
}

#[tokio::test]
async fn missing_configured_skill_path_does_not_block_refresh() {
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path().to_path_buf();
    write_skill(
        &cwd,
        "review",
        "name: review\ndescription: Review the diff.",
        "Body",
    );
    let wiring = wiring_from_toml(None, &cwd).with_skills(SkillsConfig {
        paths: vec![cwd.join("missing").display().to_string()],
        ..Default::default()
    });
    let handle = spawn_host(cwd.clone(), wiring, vec![]).await;
    assert!(handle
        .skills_diagnostics()
        .iter()
        .any(|d| { d.kind == SkillDiagnosticKind::MissingPath && d.path == cwd.join("missing") }));
    let refreshed = handle
        .preview_fresh_skills(&Default::default())
        .await
        .unwrap();
    assert!(refreshed.iter().any(|s| s.name == "review"));
    assert!(handle.retire().await.unwrap().is_clean());
}
