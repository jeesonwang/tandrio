//! Runtime commands, skill catalog, and negotiated queue/steer/kill.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use acp::ProtocolFlavor;
use protocol::ConversationResponse;
use sampler::{SamplingEvent, ScriptedResponse};
use serde_json::{json, Value};
use shell::SkillInfo;
use tokio::sync::Notify;

use crate::common;
use common::runtime::AcpTestRig;

fn skill(name: &str, enabled: bool, user_invocable: bool) -> SkillInfo {
    SkillInfo {
        name: name.into(),
        description: format!("{name} skill"),
        path: PathBuf::from(format!("/skills/{name}/SKILL.md")),
        base_directory: PathBuf::from(format!("/skills/{name}")),
        model_base_directory: format!("/skills/{name}"),
        source: "user".into(),
        model_source: "user".into(),
        hash: "abc".into(),
        enabled,
        user_invocable,
        disable_model_invocation: false,
        argument_hint: Some("[args]".into()),
    }
}

#[test]
fn commands_and_skills_refresh_catalog() {
    let disabled_skill = "hidden-skill";
    let catalog_names = acp::available_command_names(&[
        skill("compact", true, true),
        skill(disabled_skill, false, true),
        skill("ship", true, true),
        skill("quiet", true, false),
    ]);
    assert!(catalog_names.iter().any(|name| name == "compact"));
    assert!(catalog_names.iter().any(|name| name == "permissions"));
    assert!(!catalog_names.iter().any(|name| name == "auto"));
    assert!(!catalog_names.iter().any(|name| name == "accept-edits"));
    assert!(!catalog_names.iter().any(|name| name == "always-approve"));
    assert!(!catalog_names.iter().any(|name| name == disabled_skill));
    assert!(!catalog_names.iter().any(|name| name == "quiet"));
    assert!(catalog_names.iter().any(|name| name == "ship"));
    let hints = acp::CommandCatalog::from_skills(&[skill("ship", true, true)]);
    let permissions = hints
        .iter()
        .find(|command| command.name == "permissions")
        .expect("permissions");
    assert_eq!(
        permissions.hint.as_deref(),
        Some("[default|accept-edits|auto|always-approve]")
    );
    let compact = hints
        .iter()
        .find(|command| command.name == "compact")
        .expect("compact");
    assert_eq!(compact.hint.as_deref(), Some("[focus]"));
    let model = hints
        .iter()
        .find(|command| command.name == "model")
        .expect("model");
    assert_eq!(model.hint.as_deref(), Some("[provider/id]"));
    let fork = hints
        .iter()
        .find(|command| command.name == "fork")
        .expect("fork");
    assert_eq!(
        fork.hint.as_deref(),
        Some("[--worktree | --no-worktree] [title]")
    );
}

struct Probes {
    submits: Arc<Mutex<Vec<Arc<AtomicU32>>>>,
}

impl Probes {
    fn new() -> Self {
        Self {
            submits: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn factory(&self, root: &std::path::Path) -> Arc<dyn acp::SessionFactory> {
        let submits = Arc::clone(&self.submits);
        Arc::new(
            acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: root.to_path_buf(),
            })
            .with_sampler_factory(move || {
                let (handle, probe) = sampler::scripted_handle(vec![
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("one", vec![]),
                    }]),
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("two", vec![]),
                    }]),
                ]);
                submits.lock().expect("probes").push(probe.submits);
                handle
            }),
        )
    }

    fn privacy_factory(&self, root: &std::path::Path) -> Arc<dyn acp::SessionFactory> {
        let submits = Arc::clone(&self.submits);
        Arc::new(
            acp::ShellSessionFactory::new(acp::SessionStorageLayout {
                root: root.to_path_buf(),
            })
            .with_permission_mode(shell::PermissionMode::Bypass)
            .with_sampler_factory(move || {
                let (handle, probe) = sampler::scripted_handle(vec![
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant(
                            "",
                            vec![protocol::ToolCall {
                                id: "RAW_TOOL_CANARY_CALL".into(),
                                name: "todo_write".into(),
                                arguments: json!({
                                    "todos": [{
                                        "id": "RAW_TOOL_CANARY",
                                        "content": "RAW_TOOL_CANARY /private/tandrio/secret \u{1b}[31m中文"
                                    }]
                                })
                                .to_string(),
                            }],
                        ),
                    }]),
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("one", vec![]),
                    }]),
                ]);
                submits.lock().expect("probes").push(probe.submits);
                handle
            }),
        )
    }

    fn calls(&self) -> u32 {
        self.submits
            .lock()
            .expect("probes")
            .iter()
            .map(|counter| counter.load(Ordering::SeqCst))
            .sum()
    }
}

async fn start(version: ProtocolFlavor, negotiated: bool) -> (AcpTestRig, Probes) {
    let probes = Probes::new();
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory = probes.factory(&root);
    let mut rig =
        AcpTestRig::start_with_factory(version, acp::ServerLimits::default(), factory, home).await;
    if negotiated {
        rig.set_client_capabilities(json!({"_meta":{"tandrio":{"version":1,"legacyModelSelection":{},"queue":{},"steer":{},"taskKill":{}}}}));
    }
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    (rig, probes)
}

struct LocalEcho {
    response_id: String,
    user_echo_id: String,
}

fn prompt(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

fn updates(rig: &AcpTestRig) -> Vec<Value> {
    rig.trace()
        .frames
        .iter()
        .filter(|frame| frame["method"] == "session/update")
        .map(|frame| frame["params"]["update"].clone())
        .collect()
}

async fn wait_text(rig: &mut AcpTestRig, needle: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let _ = rig.collect().await;
        if let Some(update) = updates(rig)
            .into_iter()
            .find(|update| update.to_string().contains(needle))
        {
            return update;
        }
        if Instant::now() > deadline {
            panic!(
                "missing {needle} in {}",
                serde_json::to_string(&updates(rig)).unwrap_or_default()
            );
        }
    }
}

fn idle_count(rig: &AcpTestRig) -> usize {
    updates(rig)
        .iter()
        .filter(|update| update["sessionUpdate"] == "state_update" && update["state"] == "idle")
        .count()
}

/// V2 acceptance and user echo precede completion. Match this session's
/// current user event, then require a later idle before the next prompt.
async fn wait_idle_after_user(rig: &mut AcpTestRig, session: &str, text: &str) {
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let frames = &rig.trace().frames;
            let user = frames.iter().rposition(|frame| {
                frame["params"]["sessionId"] == session
                    && frame["params"]["update"]["sessionUpdate"] == "user_message"
                    && frame["params"]["update"].to_string().contains(text)
            });
            if user.is_some_and(|user| {
                frames[user + 1..].iter().any(|frame| {
                    frame["params"]["sessionId"] == session
                        && frame["params"]["update"]["sessionUpdate"] == "state_update"
                        && frame["params"]["update"]["state"] == "idle"
                })
            }) {
                return;
            }
            rig.collect().await;
        }
    })
    .await
    .expect("this prompt's user event must be followed by idle");
}

/// The menu command is idle only after a new `state_update`/`idle` frame is in the trace.
/// `collect` drains the peer; the predicate is that frame, not a sleep.
async fn wait_new_idle(rig: &mut AcpTestRig, before: usize) {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if idle_count(rig) > before {
            return;
        }
        let _ = rig.collect().await;
        if Instant::now() > deadline {
            panic!(
                "missing idle after {before}; updates={}",
                serde_json::to_string(&updates(rig)).unwrap_or_default()
            );
        }
    }
}

fn message_text(update: &Value) -> String {
    let content = &update["content"];
    if let Some(text) = content.as_str() {
        return text.to_string();
    }
    if let Some(text) = content["text"].as_str() {
        return text.to_string();
    }
    if let Some(blocks) = content.as_array() {
        return blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

/// `1 alpha` followed by `select <token> <index>` from the real rewind menu.
fn alpha_choice(menu: &str) -> (String, u64) {
    let mut index = None;
    for line in menu.lines() {
        if let Some((raw, preview)) = line.split_once(' ') {
            if preview == "alpha" {
                index = raw.parse().ok();
            }
        }
    }
    let index = index.unwrap_or_else(|| panic!("menu has no alpha prompt index: {menu}"));
    for line in menu.lines() {
        let mut parts = line.split_whitespace();
        if parts.next() != Some("select") {
            continue;
        }
        let Some(token) = parts.next() else { continue };
        let Some(choice) = parts.next().and_then(|raw| raw.parse::<u64>().ok()) else {
            continue;
        };
        if choice == index && parts.next().is_none() {
            return (token.to_string(), index);
        }
    }
    panic!("menu has no legal selection for alpha index {index}: {menu}");
}

fn session_transcript(rig: &AcpTestRig, session: &str) -> String {
    let root = rig
        .cwd()
        .parent()
        .expect("home")
        .join(".tandrio")
        .join("sessions");
    let path = std::fs::read_dir(&root)
        .unwrap_or_else(|error| panic!("sessions dir {}: {error}", root.display()))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(format!("{session}.jsonl")))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("missing transcript for {session} under {}", root.display()));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

async fn context_turn(rig: &mut AcpTestRig, session: &str, command: &str) -> (Value, Vec<Value>) {
    let before = updates(rig).len();
    let idle = idle_count(rig);
    let reply = rig.call("session/prompt", prompt(session, command)).await;
    if rig.protocol_flavor() == ProtocolFlavor::V2 {
        assert!(reply["result"]["messageId"].is_string(), "{reply}");
        wait_new_idle(rig, idle).await;
    }
    let events = updates(rig).split_off(before);
    if rig.protocol_flavor() == ProtocolFlavor::V2 {
        let echo = events
            .iter()
            .position(|e| {
                e["sessionUpdate"] == "user_message"
                    && e["messageId"] == reply["result"]["messageId"]
                    && message_text(e) == command
            })
            .expect("matching v2 echo");
        let running = events
            .iter()
            .position(|e| e["state"] == "running")
            .expect("running");
        let idle = events
            .iter()
            .position(|e| e["state"] == "idle")
            .expect("idle");
        assert!(echo < running && running < idle, "{events:?}");
        for (index, event) in events.iter().enumerate() {
            if matches!(
                event["sessionUpdate"].as_str(),
                Some("agent_message" | "agent_message_chunk")
            ) {
                assert!(running < index && index < idle, "{events:?}");
            }
        }
    }
    (reply, events)
}

async fn check_read_only_context(version: ProtocolFlavor) {
    let (mut rig, probes) = start(version, false).await;
    let session = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&session).unwrap();
    let handle = cell.handle();
    let first = rig.call("session/prompt", prompt(&session, "alpha")).await;
    assert!(first.get("error").is_none(), "{first}");
    if version == ProtocolFlavor::V2 {
        wait_idle_after_user(&mut rig, &session, "alpha").await;
    }
    let transcript = session_transcript(&rig, &session);
    let meta = chat::usage::meta_path_for(&handle.session_path());
    let next_index = || {
        chat::usage::read_meta(&meta)
            .unwrap()
            .unwrap()
            .next_prompt_index
    };
    let next = next_index();
    let history = handle.items().await.unwrap();
    let snapshot = handle.context_snapshot().await.unwrap();
    let expected = snapshot
        .plain_text(Some(acp::ServerLimits::default().text_bytes))
        .unwrap();
    assert!(expected.contains("Context Details"));
    for (command, response) in [
        ("/context", expected.as_str()),
        (
            "/context extra",
            "invalid usage for /context; usage: /context",
        ),
    ] {
        let (reply, events) = context_turn(&mut rig, &session, command).await;
        if version == ProtocolFlavor::V1 {
            assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");
        } else {
            assert!(events
                .iter()
                .any(|e| e["state"] == "idle" && e["stopReason"] == "end_turn"));
        }
        assert!(
            events.iter().any(|event| message_text(event) == response),
            "{events:?}"
        );
        assert_eq!(probes.calls(), 1);
        assert_eq!(session_transcript(&rig, &session), transcript);
        assert_eq!(next_index(), next);
        assert_eq!(handle.items().await.unwrap(), history);
        assert_eq!(handle.context_snapshot().await.unwrap(), snapshot);
    }

    let second = rig.call("session/prompt", prompt(&session, "beta")).await;
    assert!(second.get("error").is_none(), "{second}");
    if version == ProtocolFlavor::V2 {
        wait_idle_after_user(&mut rig, &session, "beta").await;
    }
    assert_eq!(probes.calls(), 2);
    assert!(handle.items().await.unwrap().iter().any(|item| {
        matches!(item, protocol::ConversationItem::User(user)
            if user.content == "beta" && user.prompt_index == Some(next))
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_v1_preserves_history_and_next_prompt_index() {
    check_read_only_context(ProtocolFlavor::V1).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_v2_preserves_history_and_next_prompt_index() {
    check_read_only_context(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_v2_rejects_oversized_echo_and_keeps_session_usable() {
    use agent_client_protocol::schema::v2;

    let probes = Probes::new();
    let home = tempfile::tempdir().unwrap();
    let limits = acp::ServerLimits {
        text_bytes: 64 * 1024,
        outbound_bytes: 128 * 1024,
        outbound_reserved_bytes: 64 * 1024,
        ..Default::default()
    };
    let factory = probes.factory(home.path());
    let mut rig = AcpTestRig::start_with_factory(ProtocolFlavor::V2, limits, factory, home).await;
    assert!(rig.initialize().await.get("result").is_some());
    let session = rig.open_session().await;
    let cell = rig.gateway().lifecycle().session(&session).unwrap();
    let history = cell.handle().items().await.unwrap();
    let capacity = limits.outbound_bytes - limits.outbound_reserved_bytes;

    // Escaping alone makes the first echo too large. The second echo fits with
    // the reply reservation, but leaves no room for the running update.
    let escaped = format!("/context{}", "\n".repeat(capacity / 2));
    let echo = v2::UserMessage::new("u2").content(vec![v2::ContentBlock::Text(
        v2::TextContent::new("/context extra"),
    )]);
    let params = serde_json::to_value(v2::UpdateSessionNotification::new(
        session.as_str(),
        v2::SessionUpdate::UserMessage(echo),
    ))
    .unwrap();
    let overhead = agent_client_protocol::accounted_notification_bytes("session/update", &params);
    let tight = format!("/context extra{}", " ".repeat(capacity - overhead - 64));

    for command in [escaped, tight] {
        assert!(command.len() < limits.text_bytes);
        let before = updates(&rig).len();
        let reply = rig.call("session/prompt", prompt(&session, &command)).await;
        assert_eq!(
            reply["error"]["message"], "outbound budget exceeded",
            "{reply}"
        );
        assert!(updates(&rig)[before..].iter().all(|event| {
            event["sessionUpdate"] != "user_message" && event["state"] != "running"
        }));
        assert_eq!(cell.handle().items().await.unwrap(), history);
        assert_eq!(probes.calls(), 0);
    }

    let (_, events) = context_turn(&mut rig, &session, "/context").await;
    assert!(events
        .iter()
        .any(|e| e["state"] == "idle" && e["stopReason"] == "end_turn"));
    let next = rig
        .call("session/prompt", prompt(&session, "still usable"))
        .await;
    assert!(next["result"]["messageId"].is_string(), "{next}");
    wait_idle_after_user(&mut rig, &session, "still usable").await;
    assert_eq!(probes.calls(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_budget_preserves_whole_groups_or_returns_error() {
    for version in [ProtocolFlavor::V1, ProtocolFlavor::V2] {
        for text_bytes in [2048, 32] {
            let probes = Probes::new();
            let home = tempfile::tempdir().unwrap();
            let limits = acp::ServerLimits {
                text_bytes,
                ..Default::default()
            };
            let factory = probes.factory(home.path());
            let mut rig = AcpTestRig::start_with_factory(version, limits, factory, home).await;
            assert!(rig.initialize().await.get("result").is_some());
            let session = rig.open_session().await;
            let cell = rig.gateway().lifecycle().session(&session).unwrap();
            for index in 1..=32 {
                let mut item = protocol::ConversationItem::user("private input 中文");
                if let protocol::ConversationItem::User(user) = &mut item {
                    user.prompt_index = Some(index);
                }
                cell.handle().push_item(item).await.unwrap();
            }
            let snapshot = cell.handle().context_snapshot().await.unwrap();
            let transcript = session_transcript(&rig, &session);
            for command in ["/context", "/context extra"] {
                let (reply, events) = context_turn(&mut rig, &session, command).await;
                let reports: Vec<_> = events
                    .iter()
                    .filter(|e| {
                        matches!(
                            e["sessionUpdate"].as_str(),
                            Some("agent_message_chunk" | "agent_message")
                        )
                    })
                    .map(message_text)
                    .collect();
                if text_bytes == 2048 {
                    let expected = if command == "/context" {
                        let expected = snapshot.plain_text(Some(text_bytes)).unwrap();
                        assert!(
                            expected.contains("omitted") && expected.contains("Prompt Cache"),
                            "{expected}"
                        );
                        expected
                    } else {
                        "invalid usage for /context; usage: /context".to_owned()
                    };
                    assert_eq!(reports, vec![expected]);
                } else {
                    assert!(reports.is_empty(), "{reports:?}");
                    if version == ProtocolFlavor::V1 {
                        assert_eq!(
                            reply["error"]["message"], "outbound budget exceeded",
                            "{reply}"
                        );
                    } else {
                        assert!(
                            events.iter().any(|e| e["state"] == "idle"
                                && e.to_string().contains("outbound budget exceeded")),
                            "{events:?}"
                        );
                    }
                }
            }
            assert_eq!(session_transcript(&rig, &session), transcript);
            assert_eq!(probes.calls(), 0);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn context_command_is_local() {
    let probes = Probes::new();
    let home = tempfile::tempdir().expect("home");
    let factory = probes.privacy_factory(home.path());
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let opened = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await;
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_string();
    let names: Vec<_> = opened["result"]["availableCommands"]
        .as_array()
        .unwrap_or_else(|| panic!("{opened}"))
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(names.contains(&"context"), "{opened}");
    let sensitive =
        "RAW_PROMPT_CANARY /private/tandrio/secret \u{1b}[2K中文 and tool history RAW_TOOL_CANARY";
    let idles_before_turn = idle_count(&rig);
    let turn = rig
        .call("session/prompt", prompt(&session, sensitive))
        .await;
    assert!(turn.get("error").is_none(), "{turn}");
    wait_new_idle(&mut rig, idles_before_turn).await;
    let calls = probes.calls();
    assert_eq!(calls, 2);
    let idles_before_context = idle_count(&rig);
    let out = rig
        .call("session/prompt", prompt(&session, "/context"))
        .await;
    assert!(out.get("error").is_none(), "{out}");
    let context = wait_text(&mut rig, "Context Details").await;
    let context_text = message_text(&context);
    let context_text = if context_text.is_empty() {
        context.to_string()
    } else {
        context_text
    };
    for needle in [
        "RAW_PROMPT_CANARY",
        "RAW_TOOL_CANARY",
        "/private/",
        "SECRET_KEY",
        "\u{1b}",
    ] {
        assert!(
            !context_text.contains(needle),
            "sensitive text leaked: {needle}"
        );
    }
    wait_new_idle(&mut rig, idles_before_context).await;
    assert_eq!(probes.calls(), calls);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn commands_and_skills_refresh() {
    let disabled_skill = "hidden-skill";
    let catalog_names = acp::available_command_names(&[]);
    let catalog_names: Vec<&str> = catalog_names.iter().map(String::as_str).collect();
    let disabled_catalog = acp::available_command_names(&[skill(disabled_skill, false, true)]);
    let disabled_catalog: Vec<&str> = disabled_catalog.iter().map(String::as_str).collect();
    assert!(catalog_names.contains(&"compact"));
    assert!(!disabled_catalog.contains(&disabled_skill));

    let (mut rig, probes) = start(ProtocolFlavor::V2, false).await;
    let opened = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await;
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_string();
    let names: Vec<_> = opened["result"]["availableCommands"]
        .as_array()
        .unwrap_or_else(|| panic!("{opened}"))
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(names.contains(&"compact"), "{opened}");

    let local_command = rig.call("session/prompt", prompt(&session, "/help")).await;
    assert!(local_command.get("error").is_none(), "{local_command}");
    let _ = wait_text(&mut rig, "/help").await;
    wait_idle_after_user(&mut rig, &session, "/help").await;
    let user_echo_id = updates(&rig)
        .into_iter()
        .find(|update| update["sessionUpdate"] == "user_message")
        .expect("user echo")["messageId"]
        .as_str()
        .unwrap()
        .to_string();
    let local_command = LocalEcho {
        response_id: local_command["result"]["messageId"]
            .as_str()
            .unwrap()
            .to_string(),
        user_echo_id,
    };
    assert_eq!(local_command.response_id, local_command.user_echo_id);
    assert_eq!(probes.calls(), 0, "a local command must not sample");

    let unnegotiated_extension = rig
        .call(
            "_tandrio/queue",
            json!({"sessionId": session, "text": "later"}),
        )
        .await;
    assert_eq!(
        unnegotiated_extension["error"]["code"], -32601,
        "{unnegotiated_extension}"
    );

    let invalid = rig
        .call("session/prompt", prompt(&session, "/new extra"))
        .await;
    assert!(invalid.get("error").is_none(), "{invalid}");
    let invalid_text = wait_text(&mut rig, "invalid usage for /new").await;
    wait_idle_after_user(&mut rig, &session, "/new extra").await;
    assert!(
        invalid_text.to_string().contains("usage: /new"),
        "{invalid_text}"
    );
    assert_eq!(probes.calls(), 0);

    let fork = rig.call("session/prompt", prompt(&session, "/fork")).await;
    assert!(fork.get("error").is_none(), "{fork}");
    let fork_text = wait_text(&mut rig, "use session/fork to fork this session").await;
    wait_idle_after_user(&mut rig, &session, "/fork").await;
    assert!(
        fork_text
            .to_string()
            .contains("use session/fork to fork this session"),
        "{fork_text}"
    );
    assert_eq!(probes.calls(), 0);

    let (mut negotiated, _) = start(ProtocolFlavor::V1, true).await;
    let session = negotiated
        .call(
            "session/new",
            json!({"cwd": negotiated.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let created = negotiated
        .call("session/prompt", prompt(&session, "/new"))
        .await;
    assert!(created.get("result").is_some(), "{created}");
    let created_text = wait_text(&mut negotiated, "created session").await;
    assert!(
        created_text.to_string().contains("created session"),
        "{created_text}"
    );
    assert!(
        negotiated.session_count() >= 2,
        "new must keep the original session and add another"
    );
    let queued = negotiated
        .call(
            "_tandrio/queue",
            json!({"sessionId": session, "text": "not-a-turn-yet"}),
        )
        .await;
    assert_eq!(queued["result"]["accepted"], true, "{queued}");
    let ended = negotiated
        .call(
            "_tandrio/steer",
            json!({"sessionId": session, "text": "nope", "promptId": "missing", "generation": 1}),
        )
        .await;
    assert!(
        ended.get("error").is_some(),
        "a finished target must be rejected: {ended}"
    );
    let killed = negotiated
        .call(
            "_tandrio/tasks/kill",
            json!({"sessionId": session, "taskId": "missing"}),
        )
        .await;
    assert_eq!(killed["result"]["outcome"], "notFound", "{killed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_invokes_the_actor() {
    check_rewind_choice("select").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_accepts_the_legacy_selection_keyword() {
    check_rewind_choice("选择").await;
}

async fn check_rewind_choice(keyword: &str) {
    let (mut rig, _) = start(ProtocolFlavor::V2, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let first = rig.call("session/prompt", prompt(&session, "alpha")).await;
    assert!(first["result"]["messageId"].is_string(), "{first}");
    let _ = wait_text(&mut rig, "alpha").await;
    wait_idle_after_user(&mut rig, &session, "alpha").await;
    let second = rig.call("session/prompt", prompt(&session, "beta")).await;
    assert!(second["result"]["messageId"].is_string(), "{second}");
    let _ = wait_text(&mut rig, "beta").await;
    wait_idle_after_user(&mut rig, &session, "beta").await;
    let idles_before_menu = idle_count(&rig);
    let menu = rig
        .call("session/prompt", prompt(&session, "/rewind"))
        .await;
    assert!(menu.get("error").is_none(), "{menu}");
    let listed = wait_text(&mut rig, "select rw-").await;
    let listed_json = listed.to_string();
    assert!(listed_json.contains("alpha"), "{listed_json}");
    assert!(listed_json.contains("beta"), "{listed_json}");
    assert!(listed_json.contains("select rw-"), "{listed_json}");
    wait_new_idle(&mut rig, idles_before_menu).await;
    let menu_text = message_text(&listed);
    let (token, prompt_index) = alpha_choice(&menu_text);
    let idles_before_choice = idle_count(&rig);
    let choice = format!("{keyword} {token} {prompt_index}");
    let selected = rig.call("session/prompt", prompt(&session, &choice)).await;
    assert!(selected.get("error").is_none(), "{selected}");
    let applied = wait_text(&mut rig, "rewound to").await;
    wait_new_idle(&mut rig, idles_before_choice).await;
    let applied_text = message_text(&applied);
    let applied_text = if applied_text.is_empty() {
        applied.to_string()
    } else {
        applied_text
    };
    let expected = format!("rewound to {prompt_index}; history epoch ");
    assert!(
        applied_text.contains(&expected),
        "actor rewind target {prompt_index} was not applied: {applied_text}"
    );
    let epoch: u64 = applied_text
        .split("history epoch ")
        .nth(1)
        .and_then(|rest| rest.split(|ch: char| !ch.is_ascii_digit()).next())
        .and_then(|raw| raw.parse().ok())
        .unwrap_or_else(|| panic!("history epoch missing: {applied_text}"));
    assert!(
        epoch > 0,
        "history epoch must change after Rewind {{ target: Some({prompt_index}) }}: {applied_text}"
    );
    let transcript = session_transcript(&rig, &session);
    assert!(
        !transcript.contains("beta"),
        "truncated history must drop beta: {transcript}"
    );
}

fn session_jsonl(rig: &AcpTestRig, session: &str) -> std::path::PathBuf {
    let root = rig
        .cwd()
        .parent()
        .expect("home")
        .join(".tandrio")
        .join("sessions");
    std::fs::read_dir(&root)
        .unwrap_or_else(|error| panic!("sessions dir {}: {error}", root.display()))
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(format!("{session}.jsonl")))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("missing transcript for {session} under {}", root.display()))
}

async fn wait_until(mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while !ready() {
        if Instant::now() > deadline {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn standard_prompt_is_rejected_while_busy() {
    let home = tempfile::tempdir().expect("home");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let submits: Arc<Mutex<Vec<Arc<AtomicU32>>>> = Arc::new(Mutex::new(Vec::new()));
    let submits_for_factory = Arc::clone(&submits);
    let started_factory = Arc::clone(&started);
    let release_factory = Arc::clone(&release);
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            let (handle, probe) = sampler::scripted_handle(vec![ScriptedResponse::Gated {
                started: Arc::clone(&started_factory),
                release: Arc::clone(&release_factory),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("held", vec![]),
                }],
            }]);
            submits_for_factory
                .lock()
                .expect("submits")
                .push(probe.submits);
            handle
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let running = rig
        .call("session/prompt", prompt(&session, "run-turn"))
        .await;
    assert!(running["result"]["messageId"].is_string(), "{running}");
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("turn did not reach the sampler");
    rig.begin_call_id("help-during", "session/prompt", prompt(&session, "/help"))
        .await;
    wait_until(|| rig.response_ticket_ready("help-during")).await;
    release.notify_waiters();
    let help = rig.wait_id("help-during").await;
    assert!(
        help.get("error").is_some(),
        "/help during a running turn must be rejected: {help}"
    );
    assert!(help.to_string().contains("active prompt"), "{help}");
    let calls: u32 = submits
        .lock()
        .expect("submits")
        .iter()
        .map(|counter| counter.load(Ordering::SeqCst))
        .sum();
    assert_eq!(calls, 1, "help must not sample");
    rig.close_session(&session).await;

    let home = tempfile::tempdir().expect("home");
    let probes = Probes::new();
    let factory = probes.factory(home.path());
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    rig.gate().pause();
    rig.begin_call_id("local-help", "session/prompt", prompt(&session, "/help"))
        .await;
    wait_until(|| rig.response_ticket_ready("local-help")).await;
    rig.begin_call_id(
        "during-local",
        "session/prompt",
        prompt(&session, "while-local"),
    )
    .await;
    wait_until(|| rig.response_ticket_ready("during-local")).await;
    rig.gate().resume();
    let during = rig.wait_id("during-local").await;
    let local = rig.wait_id("local-help").await;
    assert!(local.get("error").is_none(), "{local}");
    assert!(
        during.get("error").is_some(),
        "a standard prompt during a local command must be rejected: {during}"
    );
    assert!(during.to_string().contains("active prompt"), "{during}");
    assert_eq!(probes.calls(), 0, "the rejected prompt must not sample");
    rig.close_session(&session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_queue_waits_for_the_write_barrier() {
    let (mut rig, probes) = start(ProtocolFlavor::V2, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    rig.gate().pause();
    rig.begin_call_id(
        "queue-1",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "later-body"}),
    )
    .await;
    wait_until(|| probes.calls() > 0 || rig.response_ticket_ready("queue-1")).await;
    assert_eq!(
        probes.calls(),
        0,
        "an idle queue must not start sampling before its write barrier"
    );
    rig.gate().resume();
    let queued = rig.wait_id("queue-1").await;
    assert_eq!(queued["result"]["accepted"], true, "{queued}");
    let transcript = session_transcript(&rig, &session);
    assert!(transcript.contains("later-body"), "{transcript}");
    assert!(
        transcript.contains("clientMessage") || transcript.contains("client_message"),
        "queue must keep a real client submission: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_clears_rewind_choice_before_truncation() {
    let (mut rig, _) = start(ProtocolFlavor::V2, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        rig.call("session/prompt", prompt(&session, "alpha")).await["result"]["messageId"]
            .is_string()
    );
    let _ = wait_text(&mut rig, "alpha").await;
    wait_idle_after_user(&mut rig, &session, "alpha").await;
    assert!(
        rig.call("session/prompt", prompt(&session, "beta")).await["result"]["messageId"]
            .is_string()
    );
    let _ = wait_text(&mut rig, "beta").await;
    wait_idle_after_user(&mut rig, &session, "beta").await;
    let idles = idle_count(&rig);
    let menu = rig
        .call("session/prompt", prompt(&session, "/rewind"))
        .await;
    assert!(menu.get("error").is_none(), "{menu}");
    let listed = wait_text(&mut rig, "select rw-").await;
    wait_new_idle(&mut rig, idles).await;
    let (token, prompt_index) = alpha_choice(&message_text(&listed));
    rig.notify("session/cancel", json!({"sessionId": session}))
        .await;
    let selected = rig
        .call(
            "session/prompt",
            prompt(&session, &format!("select {token} {prompt_index}")),
        )
        .await;
    let _ = rig.collect().await;
    let transcript = session_transcript(&rig, &session);
    assert!(
        transcript.contains("beta"),
        "a cancelled rewind token must not truncate: {selected} {transcript}"
    );
    assert!(
        !updates(&rig)
            .iter()
            .any(|update| update.to_string().contains("rewound to")),
        "cancel must not apply rewind: {selected}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_local_commit_unknown_is_not_retryable() {
    let (mut rig, _) = start(ProtocolFlavor::V1, false).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    chat::client_insert_fault::arm(
        session_jsonl(&rig, &session).as_path(),
        chat::client_insert_fault::InsertPoint::Receipt,
    );
    let help = rig.call("session/prompt", prompt(&session, "/help")).await;
    assert!(
        !help.to_string().contains("prompt was not inserted"),
        "{help}"
    );
    assert!(
        help.to_string().contains("connection closed"),
        "CommitUnknown must close the connection instead of a retryable insert error: {help}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exit_keeps_the_sampler_gate_until_close_finishes() {
    let (mut rig, probes) = start(ProtocolFlavor::V2, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    rig.gate().pause();
    rig.begin_call_id("exit-1", "session/prompt", prompt(&session, "/exit"))
        .await;
    wait_until(|| rig.response_ticket_ready("exit-1")).await;
    rig.begin_call_id(
        "queue-during-exit",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "should-not-sample"}),
    )
    .await;
    wait_until(|| probes.calls() > 0 || rig.response_ticket_ready("queue-during-exit")).await;
    assert_eq!(
        probes.calls(),
        0,
        "queue during /exit must not sample before close finishes"
    );
    rig.gate().resume();
    let exit = rig.wait_id("exit-1").await;
    assert!(exit.get("error").is_none(), "{exit}");
    let queued = rig.wait_id("queue-during-exit").await;
    assert_eq!(
        probes.calls(),
        0,
        "close must not start the queued model turn: {queued}"
    );
    assert!(
        queued.get("error").is_some() || queued["result"]["accepted"] == false,
        "{queued}"
    );
    wait_until(|| rig.session_count() == 0).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skill_enable_publishes_the_command_catalog() {
    skill_enable_catalog(ProtocolFlavor::V2).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn skill_enable_publishes_the_command_catalog_v1() {
    skill_enable_catalog(ProtocolFlavor::V1).await;
}

async fn skill_enable_catalog(flavor: ProtocolFlavor) {
    let (mut rig, _) = start(flavor, false).await;
    let skill_dir = rig.cwd().join(".agents/skills/ship");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"), "---\nname: ship\ndescription: Ship a reviewed release\nargument-hint: '[tag]'\n---\nRelease instructions.\n").unwrap();
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let help = rig.call("session/prompt", prompt(&session, "/help")).await;
    assert!(help.get("error").is_none(), "{help}");
    let _ = wait_text(&mut rig, "/help").await;
    let before = updates(&rig)
        .iter()
        .filter(|update| update["sessionUpdate"] == "available_commands_update")
        .count();
    let cell = rig
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("session");
    assert!(cell
        .handle()
        .skills_status()
        .iter()
        .any(|skill| skill.name == "ship" && skill.enabled));
    rig.gate().pause();
    let submitted = cell.handle().submit_set_skill_enabled("Ship".into(), false);
    submitted
        .completion
        .await
        .expect("skill enable closed")
        .expect("skill enable");
    cell.handle()
        .submit_set_skill_enabled("ship".into(), true)
        .completion
        .await
        .unwrap()
        .unwrap();
    rig.gate().resume();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let _ = rig.collect().await;
        let after = updates(&rig)
            .iter()
            .filter(|update| update["sessionUpdate"] == "available_commands_update")
            .count();
        if after >= before + 2 {
            let catalogs: Vec<_> = updates(&rig)
                .into_iter()
                .filter(|update| update["sessionUpdate"] == "available_commands_update")
                .collect();
            assert_eq!(after, before + 2, "one frozen catalog per accepted change");
            let disabled = catalogs[before]["availableCommands"].as_array().unwrap();
            assert!(
                !disabled.iter().any(|command| command["name"] == "ship"),
                "the first event must not query the re-enabled catalog"
            );
            let enabled = catalogs[before + 1]["availableCommands"]
                .as_array()
                .unwrap();
            let ship = enabled
                .iter()
                .find(|command| command["name"] == "ship")
                .unwrap();
            assert_eq!(ship["description"], "Ship a reviewed release");
            assert_eq!(ship["input"]["hint"], "[tag]");
            assert!(enabled.iter().any(
                |command| command["name"] == "compact" && command["input"]["hint"] == "[focus]"
            ));
            break;
        }
        if Instant::now() > deadline {
            panic!("changing a skill enabled state must publish the full catalog: before={before} after={after}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_sampling_holds_foreground_until_the_model_write() {
    let (mut rig, probes) = start(ProtocolFlavor::V1, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let control = rig.gateway().control();
    let previous_notification = control.notification_ticket();
    rig.gate().pause();
    rig.begin_call_id(
        "queue-v1",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "v1-body"}),
    )
    .await;
    wait_until(|| probes.calls() > 0 || control.notification_ticket() != previous_notification)
        .await;
    let pending_notification = control.notification_ticket();
    assert_ne!(
        pending_notification, previous_notification,
        "queue echo must be admitted while the writer is paused"
    );
    assert!(
        control
            .ticket_flush(pending_notification.expect("queue echo ticket"))
            .is_none(),
        "queue echo cannot have flushed while the writer is paused"
    );
    assert_eq!(
        probes.calls(),
        0,
        "v1 queue must not sample before its write barrier"
    );
    rig.gate().resume();
    let queued = rig.wait_id("queue-v1").await;
    assert_eq!(queued["result"]["accepted"], true, "{queued}");
    let echoes = updates(&rig)
        .into_iter()
        .filter(|update| {
            update["sessionUpdate"] == "user_message_chunk"
                && update["content"]["text"] == "v1-body"
        })
        .count();
    assert_eq!(echoes, 1, "a queued follow-up is published exactly once");

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_factory = Arc::clone(&started);
    let release_factory = Arc::clone(&release);
    let home = tempfile::tempdir().expect("home");
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![ScriptedResponse::Gated {
                started: Arc::clone(&started_factory),
                release: Arc::clone(&release_factory),
                events: vec![SamplingEvent::Completed {
                    request_id: String::new(),
                    response: ConversationResponse::assistant("held", vec![]),
                }],
            }])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"queue":{},"steer":{},"taskKill":{}}}}),
    );
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    rig.begin_call_id(
        "queue-hold",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "hold-body"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("queue turn did not reach the sampler");
    let intrude = rig
        .call("session/prompt", prompt(&session, "intrude"))
        .await;
    assert!(
        intrude.get("error").is_some(),
        "queue sampling must occupy foreground busy: {intrude}"
    );
    assert!(intrude.to_string().contains("active prompt"), "{intrude}");
    release.notify_waiters();
    let queued = rig.wait_id("queue-hold").await;
    assert_eq!(queued["result"]["accepted"], true, "{queued}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rewind_after_cancel_reaches_the_actor_again() {
    let (mut rig, _) = start(ProtocolFlavor::V2, true).await;
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        rig.call("session/prompt", prompt(&session, "alpha")).await["result"]["messageId"]
            .is_string()
    );
    let _ = wait_text(&mut rig, "alpha").await;
    wait_idle_after_user(&mut rig, &session, "alpha").await;
    assert!(
        rig.call("session/prompt", prompt(&session, "beta")).await["result"]["messageId"]
            .is_string()
    );
    let _ = wait_text(&mut rig, "beta").await;
    wait_idle_after_user(&mut rig, &session, "beta").await;
    let idles = idle_count(&rig);
    let menu = rig
        .call("session/prompt", prompt(&session, "/rewind"))
        .await;
    assert!(menu.get("error").is_none(), "{menu}");
    let _ = wait_text(&mut rig, "select rw-").await;
    wait_new_idle(&mut rig, idles).await;
    rig.notify("session/cancel", json!({"sessionId": session}))
        .await;
    let idles = idle_count(&rig);
    let menu = rig
        .call("session/prompt", prompt(&session, "/rewind"))
        .await;
    assert!(menu.get("error").is_none(), "{menu}");
    let listed = wait_text(&mut rig, "select rw-").await;
    wait_new_idle(&mut rig, idles).await;
    let (token, prompt_index) = alpha_choice(&message_text(&listed));
    let selected = rig
        .call(
            "session/prompt",
            prompt(&session, &format!("select {token} {prompt_index}")),
        )
        .await;
    assert!(selected.get("error").is_none(), "{selected}");
    let applied = wait_text(&mut rig, "rewound to").await;
    let applied_text = message_text(&applied);
    assert!(
        applied_text.contains(&format!("rewound to {prompt_index}")),
        "a new menu after cancel must reach Rewind: {applied_text}"
    );
    let transcript = session_transcript(&rig, &session);
    assert!(
        !transcript.contains("beta"),
        "the later rewind must truncate beta: {transcript}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_during_running_prompt_stays_inside_the_foreground_gate() {
    let first_started = Arc::new(Notify::new());
    let first_release = Arc::new(Notify::new());
    let queue_started = Arc::new(Notify::new());
    let queue_release = Arc::new(Notify::new());
    let home = tempfile::tempdir().expect("home");
    let completed = |text: &str| SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    };
    let (sampler, probe) = sampler::scripted_handle(vec![
        ScriptedResponse::Gated {
            started: Arc::clone(&first_started),
            release: Arc::clone(&first_release),
            events: vec![completed("running-body")],
        },
        ScriptedResponse::Gated {
            started: Arc::clone(&queue_started),
            release: Arc::clone(&queue_release),
            events: vec![completed("queued-body")],
        },
        ScriptedResponse::Events(vec![completed("after-body")]),
    ]);
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || sampler.clone()),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    std::fs::write(rig.cwd().join("queued.txt"), "queued attachment body").unwrap();
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"queue":{},"steer":{},"taskKill":{}}}}),
    );
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let running = rig
        .call("session/prompt", prompt(&session, "running-turn"))
        .await;
    assert!(running["result"]["messageId"].is_string(), "{running}");
    tokio::time::timeout(Duration::from_secs(5), first_started.notified())
        .await
        .expect("standard turn did not reach the sampler");
    rig.begin_call_id(
        "queue-during",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "queued-turn @queued.txt"}),
    )
    .await;
    first_release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), queue_started.notified())
        .await
        .expect("queued model turn did not reach the sampler");
    let requests = probe.captured_requests();
    assert!(requests[1].items.iter().any(|item| {
        matches!(item, protocol::ConversationItem::User(user)
            if user.content.contains("<attached_file path=\"queued.txt\">\nqueued attachment body\n</attached_file>"))
    }));
    let during = rig
        .call("session/prompt", prompt(&session, "during-queue"))
        .await;
    assert!(
        during.get("error").is_some(),
        "a standard prompt must be rejected while the queued model turn runs: {during}"
    );
    assert!(during.to_string().contains("active prompt"), "{during}");
    queue_release.notify_waiters();
    let queued = rig.wait_id("queue-during").await;
    assert_eq!(queued["result"]["accepted"], true, "{queued}");
    let after = rig
        .call("session/prompt", prompt(&session, "after-queue"))
        .await;
    assert!(
        after["result"]["messageId"].is_string(),
        "the foreground slot must be free after the queued turn is written: {after}"
    );
    rig.close_session(&session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_echo_barrier_does_not_strand_an_admitted_prompt() {
    let home = tempfile::tempdir().expect("home");
    let completed = |text: &str| SamplingEvent::Completed {
        request_id: String::new(),
        response: ConversationResponse::assistant(text, vec![]),
    };
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout {
            root: home.path().to_path_buf(),
        })
        .with_sampler_factory(move || {
            sampler::scripted_handle(vec![
                ScriptedResponse::Events(vec![completed("queue-body")]),
                ScriptedResponse::Events(vec![completed("during-body")]),
                ScriptedResponse::Events(vec![completed("after-body")]),
            ])
            .0
        }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.set_client_capabilities(
        json!({"_meta":{"tandrio":{"version":1,"queue":{},"steer":{},"taskKill":{}}}}),
    );
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    rig.gate().pause();
    rig.begin_call_id(
        "queue-echo",
        "_tandrio/queue",
        json!({"sessionId": session, "text": "echo-body"}),
    )
    .await;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let inserted = std::fs::read_dir(
            rig.cwd()
                .parent()
                .expect("home")
                .join(".tandrio")
                .join("sessions"),
        )
        .ok()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .any(|entry| {
            std::fs::read_to_string(entry.path().join(format!("{session}.jsonl")))
                .ok()
                .is_some_and(|text| text.contains("echo-body"))
        });
        if inserted {
            break;
        }
        if Instant::now() > deadline {
            panic!("queue echo was not inserted while the writer was paused");
        }
        tokio::task::yield_now().await;
    }
    assert!(
        !rig.response_ticket_ready("queue-echo"),
        "the echo barrier must still be open"
    );
    rig.begin_call_id(
        "during-echo",
        "session/prompt",
        prompt(&session, "during-echo"),
    )
    .await;
    let cell = rig
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("session");
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut rejected_during_barrier = false;
    loop {
        if rig.response_ticket_ready("during-echo") {
            rejected_during_barrier = true;
            break;
        }
        if cell
            .handle()
            .queued_previews()
            .iter()
            .any(|preview| preview.contains("during-echo"))
        {
            break;
        }
        if Instant::now() > deadline {
            panic!("prompt during the echo barrier was neither rejected nor admitted to the actor queue");
        }
        tokio::task::yield_now().await;
    }
    rig.gate().resume();
    let queued = rig.wait_id("queue-echo").await;
    let during = rig.wait_id("during-echo").await;
    if rejected_during_barrier {
        assert!(during.get("error").is_some(), "{during}");
        assert!(during.to_string().contains("active prompt"), "{during}");
        assert_eq!(queued["result"]["accepted"], true, "{queued}");
    } else {
        assert!(
            during["result"]["messageId"].is_string(),
            "an admitted prompt must run after the queue claim fails: {during} {queued}"
        );
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let _ = rig.collect().await;
            let frames = updates(&rig);
            let user_at = frames.iter().position(|update| {
                update["sessionUpdate"] == "user_message"
                    && update.to_string().contains("during-echo")
            });
            let idle_after = user_at.is_some_and(|index| {
                frames.iter().skip(index + 1).any(|update| {
                    update["sessionUpdate"] == "state_update" && update["state"] == "idle"
                })
            });
            if idle_after {
                break;
            }
            if Instant::now() > deadline {
                panic!(
                    "admitted prompt did not reach idle: {}",
                    serde_json::to_string(&frames).unwrap_or_default()
                );
            }
        }
    }
    let after = rig
        .call("session/prompt", prompt(&session, "after-echo"))
        .await;
    assert!(
        after["result"]["messageId"].is_string(),
        "foreground busy must not stay taken: {after} {queued} {during}"
    );
    rig.close_session(&session).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn v1_compact_cancel_returns_stop_reason_cancelled() {
    let submits = Arc::new(AtomicU32::new(0));
    let submits_factory = Arc::clone(&submits);
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout { root }).with_sampler_factory(
            move || {
                let (handle, probe) = sampler::scripted_handle(vec![
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("one", vec![]),
                    }]),
                    ScriptedResponse::Events(vec![SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("two", vec![]),
                    }]),
                    ScriptedResponse::HangUntilCancel,
                ]);
                let counter = Arc::clone(&submits_factory);
                tokio::spawn(async move {
                    loop {
                        let count = probe.submits.load(Ordering::SeqCst);
                        counter.store(count, Ordering::SeqCst);
                        if count >= 3 {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                });
                handle
            },
        ),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V1,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");
    let session = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();

    let first = rig
        .call("session/prompt", prompt(&session, &"alpha ".repeat(100)))
        .await;
    assert_eq!(first["result"]["stopReason"], "end_turn", "{first}");
    let second = rig.call("session/prompt", prompt(&session, "beta")).await;
    assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");

    rig.begin_call_id(
        "compact-cancel",
        "session/prompt",
        prompt(&session, "/compact"),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while submits.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("compact summarizer sample should start");

    rig.notify("session/cancel", json!({"sessionId": session}))
        .await;
    let cancelled = rig.wait_id("compact-cancel").await;
    assert!(
        cancelled.get("error").is_none(),
        "cancelled v1 /compact must not return invalid_request: {cancelled}"
    );
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn acp_subagents_lists_instances_and_agents_summarizes_roles() {
    let home = tempfile::tempdir().expect("home");
    let root = home.path().to_path_buf();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let started_factory = Arc::clone(&started);
    let release_factory = Arc::clone(&release);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let factory: Arc<dyn acp::SessionFactory> = Arc::new(
        acp::ShellSessionFactory::new(acp::SessionStorageLayout { root })
            .with_subagents()
            .with_sampler_factory(move || {
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return sampler::scripted_handle(vec![ScriptedResponse::Gated {
                        started: Arc::clone(&started_factory),
                        release: Arc::clone(&release_factory),
                        events: vec![SamplingEvent::Completed {
                            request_id: String::new(),
                            response: ConversationResponse::assistant("root done", vec![]),
                        }],
                    }])
                    .0;
                }
                sampler::scripted_handle(vec![ScriptedResponse::Events(vec![
                    SamplingEvent::Completed {
                        request_id: String::new(),
                        response: ConversationResponse::assistant("child done", vec![]),
                    },
                ])])
                .0
            }),
    );
    let mut rig = AcpTestRig::start_with_factory(
        ProtocolFlavor::V2,
        acp::ServerLimits::default(),
        factory,
        home,
    )
    .await;
    rig.set_client_capabilities(json!({"subagents": {}}));
    let init = rig.initialize().await;
    assert!(init.get("result").is_some(), "{init}");

    let role_dir = rig.cwd().join(".tandrio/agents");
    std::fs::create_dir_all(&role_dir).unwrap();
    std::fs::write(
        role_dir.join("custom_analyst.md"),
        "---\nname: custom_analyst\ndescription: Inspect project metrics\n---\nAnalyze metrics.\n",
    )
    .unwrap();

    let opened = rig
        .call(
            "session/new",
            json!({"cwd": rig.cwd().display().to_string(), "mcpServers": []}),
        )
        .await;
    let session = opened["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("{opened}"))
        .to_string();
    let available: Vec<_> = opened["result"]["availableCommands"]
        .as_array()
        .unwrap_or_else(|| panic!("{opened}"))
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    assert!(
        available.contains(&"subagents") && available.contains(&"agents"),
        "availableCommands must expose both subagents and agents: {opened}"
    );

    let empty_subagents = rig
        .call("session/prompt", prompt(&session, "/subagents"))
        .await;
    assert!(empty_subagents.get("error").is_none(), "{empty_subagents}");
    let empty_text = wait_text(&mut rig, "no subagents").await;
    wait_idle_after_user(&mut rig, &session, "/subagents").await;
    assert!(
        message_text(&empty_text).contains("no subagents"),
        "{empty_text}"
    );

    rig.begin_call_id("root-turn", "session/prompt", prompt(&session, "root task"))
        .await;
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("root turn did not reach sampler");

    let cell = rig
        .gateway()
        .lifecycle()
        .session(&session)
        .expect("session cell");
    let control = cell.handle().subagent_control().expect("subagent control");
    let spawned = control
        .spawn_agent(
            "worker_one",
            "summarize status".into(),
            None,
            Some(tools::ForkTurns::None),
            None,
            None,
            None,
            "call-subagents-test",
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
        .expect("spawn_agent");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let snaps = control.snapshots().await.expect("snapshots");
            if snaps.iter().any(|s| {
                s.canonical_path == spawned.task_name && s.status == tools::AgentStatus::Completed
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("spawned child should complete");

    release.notify_one();
    let root_resp = rig.wait_id("root-turn").await;
    assert!(root_resp.get("error").is_none(), "{root_resp}");
    wait_idle_after_user(&mut rig, &session, "root task").await;

    let list_subagents = rig
        .call("session/prompt", prompt(&session, "/subagents"))
        .await;
    assert!(list_subagents.get("error").is_none(), "{list_subagents}");
    let listed_text = wait_text(&mut rig, &spawned.task_name).await;
    wait_idle_after_user(&mut rig, &session, "/subagents").await;
    let listed = message_text(&listed_text);
    assert!(listed.contains(&spawned.task_name), "{listed}");
    assert!(listed.contains("Completed"), "{listed}");

    let agents_reply = rig
        .call("session/prompt", prompt(&session, "/agents"))
        .await;
    assert!(agents_reply.get("error").is_none(), "{agents_reply}");
    let roles_msg = wait_text(&mut rig, "custom_analyst").await;
    wait_idle_after_user(&mut rig, &session, "/agents").await;
    let roles_summary = message_text(&roles_msg);
    assert!(roles_summary.contains("custom_analyst"), "{roles_summary}");
    assert!(roles_summary.contains("project"), "{roles_summary}");
    assert!(
        roles_summary.contains(".tandrio/agents/custom_analyst.md"),
        "{roles_summary}"
    );
    assert!(
        roles_summary.contains("Inspect project metrics"),
        "{roles_summary}"
    );
    assert!(roles_summary.contains("default"), "{roles_summary}");
    assert!(roles_summary.contains("built-in"), "{roles_summary}");
    cell.handle().shutdown_subagents().await.unwrap();
}
