use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use tools::{
    is_auto_allow, SubagentControl, SubagentDelivery, SubagentError, SubagentInterruptResult,
    SubagentListResult, SubagentListRow, SubagentSpawnResult, SubagentStatus, SubagentUpdate,
    SubagentWaitResult, ToolBridge, ToolContext, ToolRunResult, MAX_DISPLAY_BYTES,
};

const MESSAGE_LIMIT: usize = 64 * 1024;
const TOOL_NAMES: [&str; 5] = [
    "spawn_subagent",
    "send_subagent_message",
    "wait_subagent",
    "interrupt_subagent",
    "list_subagents",
];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Call {
    Spawn {
        message: String,
    },
    Send {
        id: String,
        message: String,
        delivery: SubagentDelivery,
    },
    Wait {
        timeout_ms: u64,
    },
    Interrupt {
        id: String,
    },
    List,
    CloseAll,
    Shutdown,
}

struct FakeControl {
    calls: Mutex<Vec<Call>>,
    open: AtomicBool,
    list: Mutex<SubagentListResult>,
    wait: Mutex<SubagentWaitResult>,
}

impl FakeControl {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            open: AtomicBool::new(false),
            list: Mutex::new(SubagentListResult {
                agents: Vec::new(),
                truncated: false,
            }),
            wait: Mutex::new(SubagentWaitResult {
                updated: Vec::new(),
                timed_out: false,
                interrupted: false,
                truncated: false,
            }),
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().expect("calls").clone()
    }

    fn set_list(&self, result: SubagentListResult) {
        *self.list.lock().expect("list") = result;
    }

    fn set_wait(&self, result: SubagentWaitResult) {
        *self.wait.lock().expect("wait") = result;
    }
}

#[async_trait]
impl SubagentControl for FakeControl {
    async fn spawn(
        &self,
        message: String,
        _cancel: &CancellationToken,
    ) -> Result<SubagentSpawnResult, SubagentError> {
        self.calls.lock().expect("calls").push(Call::Spawn {
            message: message.clone(),
        });
        if message == "cancel-please" {
            return Err(SubagentError::Cancelled);
        }
        Ok(SubagentSpawnResult {
            agent_id: "agent-1".into(),
            submission_id: "submission-1".into(),
            status: SubagentStatus::Pending,
            resident: true,
            reloadable: true,
        })
    }

    async fn send_message(
        &self,
        id: &str,
        message: String,
        delivery: SubagentDelivery,
        _cancel: &CancellationToken,
    ) -> Result<String, SubagentError> {
        self.calls.lock().expect("calls").push(Call::Send {
            id: id.to_string(),
            message,
            delivery,
        });
        match id {
            "missing" => Err(SubagentError::NotFound),
            "frozen" => Err(SubagentError::NotResumable),
            _ => Ok(format!("submission-{id}")),
        }
    }

    async fn wait(
        &self,
        timeout_ms: u64,
        _cancel: &CancellationToken,
    ) -> Result<SubagentWaitResult, SubagentError> {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Wait { timeout_ms });
        Ok(self.wait.lock().expect("wait").clone())
    }

    async fn interrupt(&self, id: &str) -> Result<SubagentInterruptResult, SubagentError> {
        self.calls
            .lock()
            .expect("calls")
            .push(Call::Interrupt { id: id.to_string() });
        match id {
            "missing" => Err(SubagentError::NotFound),
            "frozen" => Err(SubagentError::NotResumable),
            "cancel-me" => Err(SubagentError::Cancelled),
            _ => Ok(SubagentInterruptResult {
                agent_id: id.to_string(),
                previous_status: SubagentStatus::Running,
                status: SubagentStatus::Cancelled,
            }),
        }
    }

    async fn list(&self) -> Result<SubagentListResult, SubagentError> {
        self.calls.lock().expect("calls").push(Call::List);
        Ok(self.list.lock().expect("list").clone())
    }

    async fn close_all(&self) -> Result<(), SubagentError> {
        self.calls.lock().expect("calls").push(Call::CloseAll);
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), SubagentError> {
        self.calls.lock().expect("calls").push(Call::Shutdown);
        Ok(())
    }

    async fn snapshots(&self) -> Result<Vec<tools::SubagentSnapshot>, SubagentError> {
        Ok(Vec::new())
    }

    fn has_open_agents(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    fn read_transcript(&self, _id: &str) -> Result<Vec<protocol::ConversationItem>, SubagentError> {
        Err(SubagentError::NotFound)
    }
}

fn ctx() -> ToolContext {
    ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new())
}

async fn call(bridge: &ToolBridge, name: &str, args: Value) -> ToolRunResult {
    bridge.call(ctx(), name, args, "call-1").await
}

fn outcome_name(result: &ToolRunResult) -> String {
    format!("{:?}", result.outcome)
}

fn properties(parameters: &Value) -> &serde_json::Map<String, Value> {
    parameters["properties"]
        .as_object()
        .unwrap_or_else(|| panic!("properties missing: {parameters}"))
}

fn required_names(parameters: &Value) -> Vec<String> {
    parameters["required"]
        .as_array()
        .unwrap_or_else(|| panic!("required missing: {parameters}"))
        .iter()
        .map(|value| {
            value
                .as_str()
                .unwrap_or_else(|| panic!("required entry: {value}"))
                .to_string()
        })
        .collect()
}

fn enum_strings(schema: &Value) -> Vec<String> {
    if let Some(items) = schema.get("enum").and_then(Value::as_array) {
        return items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
    }
    let mut found = Vec::new();
    let options = schema
        .get("anyOf")
        .or_else(|| schema.get("oneOf"))
        .and_then(Value::as_array);
    if let Some(options) = options {
        for option in options {
            if let Some(items) = option.get("enum").and_then(Value::as_array) {
                found.extend(items.iter().filter_map(Value::as_str).map(str::to_string));
            }
            if let Some(value) = option.get("const").and_then(Value::as_str) {
                found.push(value.to_string());
            }
        }
    }
    found
}

fn assert_rejected(fake: &FakeControl, before: usize, result: &ToolRunResult) {
    assert!(!result.ok, "{}", result.prompt_text);
    assert!(
        result.summary.contains("invalid"),
        "summary {}",
        result.summary
    );
    assert_eq!(
        fake.calls().len(),
        before,
        "controller ran for {}",
        result.prompt_text
    );
}

fn parse_success(result: &ToolRunResult) -> Value {
    assert!(result.ok, "{}", result.prompt_text);
    assert_eq!(outcome_name(result), "Succeeded");
    assert!(
        result.prompt_text.len() <= MAX_DISPLAY_BYTES,
        "json is {} bytes",
        result.prompt_text.len()
    );
    serde_json::from_str(&result.prompt_text)
        .unwrap_or_else(|err| panic!("legal json ({err}): {}", result.prompt_text))
}

fn assert_no_message(value: &Value) {
    match value {
        Value::Object(map) => {
            assert!(!map.contains_key("message"), "{value}");
            for child in map.values() {
                assert_no_message(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                assert_no_message(item);
            }
        }
        Value::String(_) | Value::Number(_) | Value::Bool(_) | Value::Null => {}
    }
}

fn object_keys(value: &Value) -> Vec<&str> {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("object: {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    keys
}

fn normal_uuid(n: u64) -> String {
    format!(
        "{:08x}-{:04x}-4{:03x}-a{:03x}-{:012x}",
        (n >> 16) as u32,
        (n >> 8) as u16,
        n & 0xfff,
        n & 0xfff,
        n
    )
}

fn list_row(id: &str, resident: bool, status: SubagentStatus) -> SubagentListRow {
    SubagentListRow {
        agent_id: id.to_string(),
        status,
        resident,
        reloadable: resident,
        submission_id: Some(normal_uuid(7)),
    }
}

fn statuses() -> [SubagentStatus; 6] {
    [
        SubagentStatus::Pending,
        SubagentStatus::Running,
        SubagentStatus::Completed,
        SubagentStatus::Failed,
        SubagentStatus::Cancelled,
        SubagentStatus::Interrupted,
    ]
}

#[tokio::test]
async fn subagent_tool_contracts() {
    assert_eq!(
        serde_json::to_value(SubagentStatus::Pending).unwrap(),
        json!("pending")
    );
    assert_eq!(
        serde_json::to_value(SubagentStatus::Running).unwrap(),
        json!("running")
    );
    assert_eq!(
        serde_json::to_value(SubagentStatus::Completed).unwrap(),
        json!("completed")
    );
    assert_eq!(
        serde_json::to_value(SubagentStatus::Failed).unwrap(),
        json!("failed")
    );
    assert_eq!(
        serde_json::to_value(SubagentStatus::Cancelled).unwrap(),
        json!("cancelled")
    );
    assert_eq!(
        serde_json::to_value(SubagentStatus::Interrupted).unwrap(),
        json!("interrupted")
    );
    assert!(serde_json::from_str::<SubagentStatus>("\"closed\"").is_err());
    assert_eq!(
        serde_json::to_value(SubagentDelivery::Steer).unwrap(),
        json!("steer")
    );
    assert_eq!(
        serde_json::to_value(SubagentDelivery::Queue).unwrap(),
        json!("queue")
    );
    assert!(serde_json::from_str::<SubagentDelivery>("\"interject\"").is_err());

    for name in TOOL_NAMES {
        assert!(is_auto_allow(name), "{name} should be auto-allowed");
    }
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("search_replace"));

    let bare = ToolBridge::mvp();
    let bare_names: Vec<String> = bare
        .tool_definitions()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for name in TOOL_NAMES {
        assert!(!bare_names.iter().any(|got| got == name), "{name} in mvp");
        assert!(!bare.contains(name));
    }
    let task_output = bare
        .tool_definitions()
        .into_iter()
        .find(|spec| spec.name == "get_task_output")
        .expect("get_task_output");
    let task_desc = task_output.description.to_ascii_lowercase();
    assert!(task_desc.contains("bash"), "{task_desc}");
    assert!(task_desc.contains("task_ids"), "{task_desc}");
    assert!(task_desc.contains("subagent"), "{task_desc}");
    assert!(task_desc.contains("300000"), "{task_desc}");
    assert!(task_desc.contains("20"), "{task_desc}");
    assert!(
        task_desc.contains("default") && task_desc.contains("timeout") && task_desc.contains('0'),
        "{task_desc}"
    );

    assert!(!bare.has_open_subagents());
    bare.close_all_subagents()
        .await
        .expect("close without controller");
    bare.shutdown_subagents()
        .await
        .expect("shutdown without controller");

    let parent = ToolBridge::new();
    let child = ToolBridge::new().with_file_op_lock(parent.file_op_lock().clone());
    let _guard = parent.file_op_lock().wait_for_path("shared.rs").await;
    let shared = child.file_op_lock().clone();
    let blocked = tokio::time::timeout(
        Duration::from_millis(150),
        shared.wait_for_path("shared.rs"),
    )
    .await;
    assert!(blocked.is_err(), "child lock must be the parent lock");
    drop(_guard);
    tokio::time::timeout(
        Duration::from_millis(500),
        child.file_op_lock().wait_for_path("shared.rs"),
    )
    .await
    .expect("shared lock should release");

    let fake = Arc::new(FakeControl::new());
    let mut bridge = ToolBridge::mvp();
    bridge.register_subagents(Arc::clone(&fake) as Arc<dyn SubagentControl>);
    let defs = bridge.tool_definitions();
    for name in TOOL_NAMES {
        assert!(defs.iter().any(|spec| spec.name == name), "missing {name}");
        assert!(bridge.contains(name));
    }
    assert!(defs.iter().any(|spec| spec.name == "bash"));

    let spawn = defs
        .iter()
        .find(|spec| spec.name == "spawn_subagent")
        .unwrap();
    let spawn_props = properties(&spawn.parameters);
    assert_eq!(spawn_props.len(), 1, "{spawn_props:?}");
    assert_eq!(spawn_props["message"]["type"], "string");
    assert_eq!(
        required_names(&spawn.parameters),
        vec!["message".to_string()]
    );
    assert_eq!(spawn.parameters["additionalProperties"], false);

    let send = defs
        .iter()
        .find(|spec| spec.name == "send_subagent_message")
        .unwrap();
    let send_props = properties(&send.parameters);
    assert!(send_props.contains_key("id"));
    assert!(send_props.contains_key("message"));
    let mut delivery = enum_strings(&send_props["delivery"]);
    delivery.sort();
    assert_eq!(delivery, vec!["queue".to_string(), "steer".to_string()]);
    assert_eq!(send_props["delivery"]["default"], "steer");
    assert!(!delivery.iter().any(|value| value == "interject"));
    let send_required = required_names(&send.parameters);
    assert!(send_required.contains(&"id".to_string()));
    assert!(send_required.contains(&"message".to_string()));
    assert!(!send_required.contains(&"delivery".to_string()));
    assert_eq!(send.parameters["additionalProperties"], false);

    let wait = defs
        .iter()
        .find(|spec| spec.name == "wait_subagent")
        .unwrap();
    let wait_props = properties(&wait.parameters);
    assert_eq!(wait_props.len(), 1, "{wait_props:?}");
    assert!(wait_props.contains_key("timeout_ms"));
    for banned in ["id", "ids", "agent_id", "task_id", "task_ids", "message"] {
        assert!(!wait_props.contains_key(banned), "{banned}");
    }
    assert_eq!(wait_props["timeout_ms"]["type"], "integer");
    assert_eq!(wait_props["timeout_ms"]["default"], 10000);
    assert!(!required_names(&wait.parameters).contains(&"timeout_ms".to_string()));
    assert_eq!(wait.parameters["additionalProperties"], false);
    let wait_desc = wait.description.to_ascii_lowercase();
    assert!(wait_desc.contains("timeout_ms"), "{wait_desc}");
    assert!(wait_desc.contains("10000"), "{wait_desc}");
    assert!(wait_desc.contains("300000"), "{wait_desc}");
    assert!(
        wait_desc.contains("no id list") || wait_desc.contains("there is no id"),
        "{wait_desc}"
    );
    assert!(
        wait_desc.contains("agent_id") || wait_desc.contains("agent id"),
        "{wait_desc}"
    );
    assert!(wait_desc.contains("status"), "{wait_desc}");
    assert!(wait_desc.contains("bash"), "{wait_desc}");
    assert!(wait_desc.contains("message"), "{wait_desc}");

    let interrupt = defs
        .iter()
        .find(|spec| spec.name == "interrupt_subagent")
        .unwrap();
    let interrupt_props = properties(&interrupt.parameters);
    assert_eq!(interrupt_props.len(), 1);
    assert_eq!(interrupt_props["id"]["type"], "string");
    assert_eq!(
        required_names(&interrupt.parameters),
        vec!["id".to_string()]
    );
    assert_eq!(interrupt.parameters["additionalProperties"], false);

    let list = defs
        .iter()
        .find(|spec| spec.name == "list_subagents")
        .unwrap();
    assert!(
        properties(&list.parameters).is_empty(),
        "{:?}",
        list.parameters
    );
    assert!(required_names(&list.parameters).is_empty());
    assert_eq!(list.parameters["additionalProperties"], false);

    let before = fake.calls().len();
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "spawn_subagent", json!({})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "spawn_subagent", json!({"message": 1})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "spawn_subagent", json!({"message": ""})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "spawn_subagent", json!({"message": " \n\t"})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "spawn_subagent",
            json!({"message": " ".repeat(MESSAGE_LIMIT + 8)}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "spawn_subagent",
            json!({"message": "a".repeat(MESSAGE_LIMIT + 1)}),
        )
        .await,
    );
    let over_char = format!("{}你", "a".repeat(MESSAGE_LIMIT - 2));
    assert_eq!(over_char.len(), MESSAGE_LIMIT + 1);
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "spawn_subagent", json!({"message": over_char})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "spawn_subagent",
            json!({"message": "hello", "interject": true}),
        )
        .await,
    );

    let spawned = parse_success(
        &call(
            &bridge,
            "spawn_subagent",
            json!({"message": "  keep\nspaces  "}),
        )
        .await,
    );
    assert_eq!(
        object_keys(&spawned),
        vec![
            "agent_id",
            "reloadable",
            "resident",
            "status",
            "submission_id"
        ]
    );
    assert_eq!(spawned["agent_id"], "agent-1");
    assert_eq!(spawned["submission_id"], "submission-1");
    assert_eq!(spawned["status"], "pending");
    assert_eq!(spawned["resident"], true);
    assert_eq!(spawned["reloadable"], true);
    assert_no_message(&spawned);
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Spawn {
            message: "  keep\nspaces  ".into(),
        })
    );

    let exact = "b".repeat(MESSAGE_LIMIT);
    let exact_result =
        parse_success(&call(&bridge, "spawn_subagent", json!({"message": exact})).await);
    assert_eq!(exact_result["agent_id"], "agent-1");
    match fake.calls().last() {
        Some(Call::Spawn { message }) => assert_eq!(message.len(), MESSAGE_LIMIT),
        other => panic!("expected spawn, got {other:?}"),
    }
    let char_boundary = format!("{}你", "a".repeat(MESSAGE_LIMIT - 3));
    assert_eq!(char_boundary.len(), MESSAGE_LIMIT);
    parse_success(&call(&bridge, "spawn_subagent", json!({"message": char_boundary})).await);
    match fake.calls().last() {
        Some(Call::Spawn { message }) => {
            assert_eq!(message.len(), MESSAGE_LIMIT);
            assert!(message.ends_with('你'));
        }
        other => panic!("expected spawn, got {other:?}"),
    }

    let before = fake.calls().len();
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"message": "hello"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "send_subagent_message", json!({"id": "agent-1"})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": 7, "message": "hello"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": true}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "  ", "message": "hello"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "\n"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "a".repeat(MESSAGE_LIMIT + 1)}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello", "delivery": "interject"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello", "delivery": "push"}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello", "delivery": 1}),
        )
        .await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello", "interject": true}),
        )
        .await,
    );

    let queued = parse_success(
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": " agent-1 ", "message": "  line\n two ", "delivery": "queue"}),
        )
        .await,
    );
    assert_eq!(object_keys(&queued), vec!["submission_id"]);
    assert_eq!(queued["submission_id"], "submission- agent-1 ");
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Send {
            id: " agent-1 ".into(),
            message: "  line\n two ".into(),
            delivery: SubagentDelivery::Queue,
        })
    );
    parse_success(
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello", "delivery": "steer"}),
        )
        .await,
    );
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Send {
            id: "agent-1".into(),
            message: "hello".into(),
            delivery: SubagentDelivery::Steer,
        })
    );
    parse_success(
        &call(
            &bridge,
            "send_subagent_message",
            json!({"id": "agent-1", "message": "hello"}),
        )
        .await,
    );
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Send {
            id: "agent-1".into(),
            message: "hello".into(),
            delivery: SubagentDelivery::Steer,
        })
    );

    let missing = call(
        &bridge,
        "send_subagent_message",
        json!({"id": "missing", "message": "hello"}),
    )
    .await;
    assert!(!missing.ok);
    assert_eq!(missing.summary, "not_found");
    assert_eq!(outcome_name(&missing), "Failed");
    let missing_body: Value = serde_json::from_str(&missing.prompt_text).expect("not_found json");
    assert_eq!(missing_body["error"], "not_found");
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Send {
            id: "missing".into(),
            message: "hello".into(),
            delivery: SubagentDelivery::Steer,
        })
    );

    let frozen = call(
        &bridge,
        "send_subagent_message",
        json!({"id": "frozen", "message": "hello"}),
    )
    .await;
    assert!(!frozen.ok);
    assert_eq!(frozen.summary, "not_resumable");
    assert_eq!(outcome_name(&frozen), "Failed");
    let frozen_body: Value = serde_json::from_str(&frozen.prompt_text).expect("not_resumable json");
    assert_eq!(frozen_body["error"], "not_resumable");
    assert!(fake.calls().iter().any(|call| matches!(
        call,
        Call::Send {
            id,
            ..
        } if id == "frozen"
    )));

    let before = fake.calls().len();
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"id": "agent-1"})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"task_ids": ["bash-1"]})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"timeout": 10000})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"timeout_ms": "10000"})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"timeout_ms": -1})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"timeout_ms": 300001})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "wait_subagent", json!({"timeout_ms": 1.5})).await,
    );

    fake.set_wait(SubagentWaitResult {
        updated: vec![SubagentUpdate {
            agent_id: "agent-1".into(),
            status: SubagentStatus::Running,
        }],
        timed_out: false,
        interrupted: false,
        truncated: false,
    });
    let waited = parse_success(&call(&bridge, "wait_subagent", json!({})).await);
    assert_eq!(
        object_keys(&waited),
        vec!["interrupted", "timed_out", "truncated", "updated"]
    );
    assert_eq!(waited["timed_out"], false);
    assert_eq!(waited["interrupted"], false);
    assert_eq!(waited["truncated"], false);
    assert_eq!(
        object_keys(&waited["updated"][0]),
        vec!["agent_id", "status"]
    );
    assert_eq!(waited["updated"][0]["agent_id"], "agent-1");
    assert_eq!(waited["updated"][0]["status"], "running");
    assert_no_message(&waited);
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Wait { timeout_ms: 10_000 })
    );

    parse_success(&call(&bridge, "wait_subagent", json!({"timeout_ms": 0})).await);
    assert_eq!(fake.calls().last(), Some(&Call::Wait { timeout_ms: 0 }));
    parse_success(&call(&bridge, "wait_subagent", json!({"timeout_ms": 300_000})).await);
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Wait {
            timeout_ms: 300_000
        })
    );

    let before = fake.calls().len();
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "interrupt_subagent", json!({})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "interrupt_subagent", json!({"id": " \n"})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(&bridge, "interrupt_subagent", json!({"id": 4})).await,
    );
    assert_rejected(
        &fake,
        before,
        &call(
            &bridge,
            "interrupt_subagent",
            json!({"id": "agent-1", "interject": true}),
        )
        .await,
    );

    let interrupted =
        parse_success(&call(&bridge, "interrupt_subagent", json!({"id": "agent-1"})).await);
    assert_eq!(
        object_keys(&interrupted),
        vec!["agent_id", "previous_status", "status"]
    );
    assert_eq!(interrupted["previous_status"], "running");
    assert_eq!(interrupted["status"], "cancelled");
    assert_no_message(&interrupted);

    let unknown = call(&bridge, "interrupt_subagent", json!({"id": "missing"})).await;
    assert!(!unknown.ok);
    assert_eq!(unknown.summary, "not_found");
    let unknown_body: Value = serde_json::from_str(&unknown.prompt_text).unwrap();
    assert_eq!(unknown_body["error"], "not_found");
    assert_eq!(
        fake.calls().last(),
        Some(&Call::Interrupt {
            id: "missing".into(),
        })
    );
    let not_resumable = call(&bridge, "interrupt_subagent", json!({"id": "frozen"})).await;
    assert_eq!(not_resumable.summary, "not_resumable");
    let not_resumable_body: Value = serde_json::from_str(&not_resumable.prompt_text).unwrap();
    assert_eq!(not_resumable_body["error"], "not_resumable");
    assert_eq!(outcome_name(&not_resumable), "Failed");

    let cancelled = call(
        &bridge,
        "spawn_subagent",
        json!({"message": "cancel-please"}),
    )
    .await;
    assert!(!cancelled.ok);
    assert_eq!(outcome_name(&cancelled), "Cancelled");
    assert_ne!(outcome_name(&cancelled), "Failed");
    let cancelled_again = call(&bridge, "interrupt_subagent", json!({"id": "cancel-me"})).await;
    assert_eq!(outcome_name(&cancelled_again), "Cancelled");
    assert_ne!(outcome_name(&cancelled_again), "Failed");

    let mut agents = Vec::new();
    for index in 0..64 {
        agents.push(list_row(
            &normal_uuid(index),
            true,
            statuses()[(index as usize) % statuses().len()],
        ));
    }
    assert_eq!(normal_uuid(0).len(), 36);
    fake.set_list(SubagentListResult {
        agents: agents.clone(),
        truncated: false,
    });
    let listed = parse_success(&call(&bridge, "list_subagents", json!({})).await);
    assert_eq!(object_keys(&listed), vec!["agents", "truncated"]);
    assert_eq!(listed["truncated"], false);
    assert_eq!(listed["agents"].as_array().unwrap().len(), 64);
    assert_no_message(&listed);
    let mut saw = Vec::new();
    for row in listed["agents"].as_array().unwrap() {
        assert_eq!(
            object_keys(row),
            vec![
                "agent_id",
                "reloadable",
                "resident",
                "status",
                "submission_id"
            ]
        );
        let status = row["status"].as_str().unwrap();
        assert!(status
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch == '_'));
        assert_ne!(status, "closed");
        saw.push(status.to_string());
    }
    for expected in [
        "pending",
        "running",
        "completed",
        "failed",
        "cancelled",
        "interrupted",
    ] {
        assert!(saw.iter().any(|status| status == expected), "{expected}");
    }

    fake.set_list(SubagentListResult {
        agents: vec![list_row(&normal_uuid(1), true, SubagentStatus::Completed)],
        truncated: true,
    });
    let flagged = parse_success(&call(&bridge, "list_subagents", json!({})).await);
    assert_eq!(flagged["truncated"], true);
    assert_eq!(flagged["agents"].as_array().unwrap().len(), 1);
    assert!(flagged["agents"][0]["submission_id"].is_string());

    // Three long resident ids fit with a few short tail rows. Later huge rows must
    // be dropped without cutting JSON or discarding the resident prefix.
    let mut mixed = Vec::new();
    let mut resident_ids = Vec::new();
    for index in 0..3 {
        let id = format!("resident-{index}-{}", "R".repeat(3000));
        resident_ids.push(id.clone());
        mixed.push(list_row(&id, true, SubagentStatus::Interrupted));
    }
    for index in 0..12 {
        mixed.push(list_row(
            &format!("tail-{index}-{}", "Z".repeat(2000)),
            false,
            SubagentStatus::Failed,
        ));
    }
    let input_ids: Vec<String> = mixed.iter().map(|row| row.agent_id.clone()).collect();
    fake.set_list(SubagentListResult {
        agents: mixed,
        truncated: false,
    });
    let trimmed = parse_success(&call(&bridge, "list_subagents", json!({})).await);
    assert_eq!(trimmed["truncated"], true);
    let got_ids: Vec<String> = trimmed["agents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["agent_id"].as_str().unwrap().to_string())
        .collect();
    assert!(!got_ids.is_empty());
    assert!(got_ids.len() < input_ids.len());
    assert_eq!(got_ids, input_ids[..got_ids.len()]);
    for id in &resident_ids {
        assert!(got_ids.iter().any(|got| got == id), "lost resident {id}");
    }
    assert_ne!(
        got_ids.last().map(String::as_str),
        input_ids.last().map(String::as_str)
    );
    assert_no_message(&trimmed);
    let mut next = SubagentListResult {
        agents: Vec::new(),
        truncated: true,
    };
    // Rebuild from the same ids the controller returned. The kept prefix must be maximal.
    let listed_agents = fake.list.lock().expect("list").agents.clone();
    next.agents = listed_agents[..=got_ids.len()].to_vec();
    let next_json = serde_json::to_string(&next).unwrap();
    assert!(
        next_json.len() > MAX_DISPLAY_BYTES,
        "prefix {} still fits in {next_json} bytes",
        got_ids.len() + 1
    );

    let mut updates = Vec::new();
    for index in 0..10 {
        updates.push(SubagentUpdate {
            agent_id: format!("wait-{index}-{}", "W".repeat(3000)),
            status: SubagentStatus::Running,
        });
    }
    let update_ids: Vec<String> = updates.iter().map(|row| row.agent_id.clone()).collect();
    fake.set_wait(SubagentWaitResult {
        updated: updates,
        timed_out: false,
        interrupted: true,
        truncated: false,
    });
    let waited = parse_success(&call(&bridge, "wait_subagent", json!({"timeout_ms": 0})).await);
    assert_eq!(waited["interrupted"], true);
    assert_eq!(waited["truncated"], true);
    assert_no_message(&waited);
    let waited_ids: Vec<String> = waited["updated"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["agent_id"].as_str().unwrap().to_string())
        .collect();
    assert!(!waited_ids.is_empty() && waited_ids.len() < update_ids.len());
    assert_eq!(waited_ids, update_ids[..waited_ids.len()]);

    assert!(!bridge.has_open_subagents());
    fake.open.store(true, Ordering::SeqCst);
    assert!(bridge.has_open_subagents());
    let before = fake.calls().len();
    bridge.close_all_subagents().await.expect("close");
    bridge.shutdown_subagents().await.expect("shutdown");
    let calls = fake.calls();
    assert_eq!(calls[before], Call::CloseAll);
    assert_eq!(calls[before + 1], Call::Shutdown);
}
