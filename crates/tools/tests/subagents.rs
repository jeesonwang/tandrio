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
            "frozen" => Err(SubagentError::NotResumable("frozen".into())),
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
            "frozen" => Err(SubagentError::NotResumable("frozen".into())),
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

#[test]
fn agent_path_resolves_arbitrary_depth_and_rejects_traversal_and_raw_ids() {
    use tools::{AgentPath, PathError};

    assert_eq!(AgentPath::root().as_str(), "/root");
    assert_eq!(AgentPath::root().depth(), 0);
    assert_eq!(AgentPath::root().parent(), None);
    assert_eq!(
        AgentPath::root().resolve("build").unwrap().as_str(),
        "/root/build"
    );
    let build = AgentPath::parse_absolute("/root/build").unwrap();
    assert_eq!(build.depth(), 1);
    assert_eq!(build.parent(), Some(AgentPath::root()));
    assert_eq!(
        build.child("recovery").unwrap().as_str(),
        "/root/build/recovery"
    );
    assert_eq!(
        build.resolve("recovery").unwrap().as_str(),
        "/root/build/recovery"
    );
    assert_eq!(
        build.resolve("/root/review").unwrap().as_str(),
        "/root/review"
    );
    // Depth > 4 is structurally valid (Spec §2: no hardcoded depth limit; only capacity limits depth).
    let deep = AgentPath::parse_absolute("/root/a/b/c/d/e").unwrap();
    assert_eq!(deep.depth(), 5);
    for bad in ["", "/root/build/", ".", "..", "Build", "root", "/root/a//b"] {
        assert!(
            matches!(build.resolve(bad), Err(PathError::InvalidPath(_))),
            "{bad}"
        );
    }
    assert!(matches!(
        AgentPath::validate_task_name("root"),
        Err(PathError::InvalidPath(_))
    ));
    assert!(matches!(
        build.resolve("0193a2b4-1234-7000-8000-000000000001"),
        Err(PathError::NonPathId)
    ));
    assert!(AgentPath::parse_absolute("/root/build/recovery")
        .unwrap()
        .matches_prefix(&build));
    assert!(!AgentPath::parse_absolute("/root/builder")
        .unwrap()
        .matches_prefix(&build));
}

#[tokio::test]
async fn v2_tools_validate_args_and_wait_bounds() {
    use tools::{
        AgentControl, AgentInterruptResult, AgentListResult, AgentListRow, AgentMessageMode,
        AgentSendResult, AgentSnapshotV2, AgentSpawnResult, AgentStatus, AgentWaitResult,
        ForkTurns, KillOutcome, TaskLogPage, TaskRecordSnapshot, TreeCleanupReport, WaitBounds,
        V2_AGENT_COORDINATION_TOOLS,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum V2Call {
        Spawn {
            task_name: String,
            message: String,
            agent_type: Option<String>,
            fork_turns: ForkTurns,
            model: Option<String>,
            reasoning_effort: Option<String>,
            caller_turn_id: Option<String>,
            caller_call_id: String,
        },
        Send {
            target: String,
            message: String,
            mode: AgentMessageMode,
            caller_turn_id: Option<String>,
            caller_call_id: String,
        },
        Interrupt {
            target: String,
            caller_turn_id: Option<String>,
            caller_call_id: String,
        },
        List {
            path_prefix: Option<String>,
        },
        Wait {
            timeout_ms: u64,
        },
    }

    struct FakeAgentControl {
        calls: Mutex<Vec<V2Call>>,
        list: Mutex<AgentListResult>,
        wait: Mutex<AgentWaitResult>,
    }

    impl FakeAgentControl {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                list: Mutex::new(AgentListResult {
                    agents: vec![AgentListRow {
                        agent_name: "/root/build".into(),
                        agent_status: AgentStatus::Completed,
                    }],
                }),
                wait: Mutex::new(AgentWaitResult {
                    message: "child finished".into(),
                    timed_out: false,
                }),
            }
        }

        fn calls(&self) -> Vec<V2Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AgentControl for FakeAgentControl {
        async fn spawn_agent(
            &self,
            task_name: &str,
            message: String,
            agent_type: Option<&str>,
            fork_turns: ForkTurns,
            model: Option<&str>,
            reasoning_effort: Option<&str>,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            _cancel: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            self.calls.lock().unwrap().push(V2Call::Spawn {
                task_name: task_name.to_string(),
                message,
                agent_type: agent_type.map(str::to_string),
                fork_turns,
                model: model.map(str::to_string),
                reasoning_effort: reasoning_effort.map(str::to_string),
                caller_turn_id: caller_turn_id.map(str::to_string),
                caller_call_id: caller_call_id.to_string(),
            });
            if task_name == "conflict" {
                return Err(SubagentError::NameConflict("name already taken".into()));
            }
            Ok(AgentSpawnResult {
                task_name: format!("/root/{task_name}"),
            })
        }

        async fn send_agent_message(
            &self,
            target: &str,
            message: String,
            mode: AgentMessageMode,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            _cancel: &CancellationToken,
        ) -> Result<AgentSendResult, SubagentError> {
            self.calls.lock().unwrap().push(V2Call::Send {
                target: target.to_string(),
                message,
                mode,
                caller_turn_id: caller_turn_id.map(str::to_string),
                caller_call_id: caller_call_id.to_string(),
            });
            if target == "/root/no_creds" || target == "no_creds" {
                return Err(SubagentError::NotResumable("credential_missing".into()));
            }
            Ok(AgentSendResult {
                accepted: true,
                message_id: "msg-1".into(),
            })
        }

        async fn interrupt_agent(
            &self,
            target: &str,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
        ) -> Result<AgentInterruptResult, SubagentError> {
            self.calls.lock().unwrap().push(V2Call::Interrupt {
                target: target.to_string(),
                caller_turn_id: caller_turn_id.map(str::to_string),
                caller_call_id: caller_call_id.to_string(),
            });
            Ok(AgentInterruptResult {
                previous_status: AgentStatus::Running,
            })
        }

        async fn list_agents(
            &self,
            path_prefix: Option<&str>,
        ) -> Result<AgentListResult, SubagentError> {
            self.calls.lock().unwrap().push(V2Call::List {
                path_prefix: path_prefix.map(str::to_string),
            });
            Ok(self.list.lock().unwrap().clone())
        }

        async fn wait_agent(
            &self,
            timeout_ms: u64,
            _cancel: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            self.calls.lock().unwrap().push(V2Call::Wait { timeout_ms });
            Ok(self.wait.lock().unwrap().clone())
        }

        async fn terminate_agent(&self, _target_path: &str) -> Result<TreeCleanupReport, SubagentError> {
            Ok(TreeCleanupReport::default())
        }

        async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            Ok(TreeCleanupReport::default())
        }

        async fn snapshots(&self) -> Result<Vec<AgentSnapshotV2>, SubagentError> {
            Ok(Vec::new())
        }

        fn has_open_agents(&self) -> bool {
            false
        }

        fn read_transcript(
            &self,
            _target_path: &str,
        ) -> Result<Vec<protocol::ConversationItem>, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn list_tree_tasks(&self) -> Result<Vec<TaskRecordSnapshot>, SubagentError> {
            Ok(Vec::new())
        }

        async fn read_tree_task_log_page(
            &self,
            _owner_session_id: Option<&str>,
            _task_id: &str,
            _offset: u64,
            _length: usize,
        ) -> Result<TaskLogPage, SubagentError> {
            Err(SubagentError::NotFound)
        }

        async fn kill_tree_task(
            &self,
            _owner_session_id: Option<&str>,
            _task_id: &str,
        ) -> Result<KillOutcome, SubagentError> {
            Ok(KillOutcome::NotFound)
        }
    }

    for name in V2_AGENT_COORDINATION_TOOLS {
        assert!(is_auto_allow(name), "{name} should be auto-allowed");
    }

    let fake = Arc::new(FakeAgentControl::new());
    let mut bridge = ToolBridge::mvp();
    bridge.register_agents(
        Arc::clone(&fake) as Arc<dyn AgentControl>,
        WaitBounds::DEFAULT,
    );
    assert!(bridge.agent_control().is_some());

    // send_agent_message omitting mode fails deserialization (invalid_arguments).
    let defs = bridge.tool_definitions();
    let send_spec = defs
        .iter()
        .find(|s| s.name == "send_agent_message")
        .expect("send_agent_message");
    assert!(required_names(&send_spec.parameters).contains(&"mode".to_string()));
    assert!(properties(&send_spec.parameters)["mode"].get("default").is_none());

    let before = fake.calls().len();
    let missing_mode = bridge
        .call(
            ctx(),
            "send_agent_message",
            json!({"target": "build", "message": "hello"}),
            "c-1",
        )
        .await;
    assert!(!missing_mode.ok);
    assert!(missing_mode.summary.contains("invalid"));
    assert_eq!(fake.calls().len(), before);

    // Non-path UUID target returns not_found.
    let non_path = bridge
        .call(
            ctx(),
            "send_agent_message",
            json!({
                "target": "0193a2b4-1234-7000-8000-000000000001",
                "message": "hello",
                "mode": "note"
            }),
            "c-2",
        )
        .await;
    assert!(!non_path.ok);
    assert_eq!(non_path.summary, "not_found");
    assert_eq!(fake.calls().len(), before);

    // Missing call_id is rejected before mutation.
    let no_call_id = bridge
        .call(
            ctx(),
            "spawn_agent",
            json!({"task_name": "build", "message": "run tests"}),
            "",
        )
        .await;
    assert!(!no_call_id.ok);
    assert_eq!(fake.calls().len(), before);

    // spawn_agent trims agent_type & fork_turns; whitespace-only normalizes to None / All.
    let spawn_res = parse_success(
        &bridge
            .call(
                ctx().with_turn_id(Some("turn-7".into())),
                "spawn_agent",
                json!({
                    "task_name": "build",
                    "message": "run tests",
                    "agent_type": "   ",
                    "fork_turns": " \t ",
                    "model": "  ",
                    "reasoning_effort": " "
                }),
                "c-spawn-1",
            )
            .await,
    );
    assert_eq!(spawn_res, json!({"task_name": "/root/build"}));
    assert_eq!(
        fake.calls().last(),
        Some(&V2Call::Spawn {
            task_name: "build".into(),
            message: "run tests".into(),
            agent_type: None,
            fork_turns: ForkTurns::All,
            model: None,
            reasoning_effort: None,
            caller_turn_id: Some("turn-7".into()),
            caller_call_id: "c-spawn-1".into(),
        })
    );

    let spawn_trimmed = parse_success(
        &bridge
            .call(
                ctx(),
                "spawn_agent",
                json!({
                    "task_name": "review",
                    "message": "inspect",
                    "agent_type": " explorer ",
                    "fork_turns": " none "
                }),
                "c-spawn-2",
            )
            .await,
    );
    assert_eq!(spawn_trimmed, json!({"task_name": "/root/review"}));
    assert_eq!(
        fake.calls().last(),
        Some(&V2Call::Spawn {
            task_name: "review".into(),
            message: "inspect".into(),
            agent_type: Some("explorer".into()),
            fork_turns: ForkTurns::None,
            model: None,
            reasoning_effort: None,
            caller_turn_id: None,
            caller_call_id: "c-spawn-2".into(),
        })
    );

    // send_agent_message returns AgentSendResult without body.
    let send_res = parse_success(
        &bridge
            .call(
                ctx(),
                "send_agent_message",
                json!({"target": "build", "message": "secret body", "mode": "steer"}),
                "c-send-1",
            )
            .await,
    );
    assert_eq!(object_keys(&send_res), vec!["accepted", "message_id"]);
    assert_eq!(send_res["accepted"], true);
    assert_no_message(&send_res);

    // list_agents exact shape.
    let list_res = parse_success(
        &bridge
            .call(ctx(), "list_agents", json!({}), "c-list-1")
            .await,
    );
    assert_eq!(
        list_res,
        json!({"agents": [{"agent_name": "/root/build", "agent_status": "completed"}]})
    );

    // interrupt_agent exact shape.
    let int_res = parse_success(
        &bridge
            .call(
                ctx(),
                "interrupt_agent",
                json!({"target": "/root/build"}),
                "c-int-1",
            )
            .await,
    );
    assert_eq!(int_res, json!({"previous_status": "running"}));

    // wait_agent clamps < min_ms (500 -> 10_000) and rejects out of bounds.
    let wait_res = parse_success(
        &bridge
            .call(ctx(), "wait_agent", json!({"timeout_ms": 500}), "c-wait-1")
            .await,
    );
    assert_eq!(fake.calls().last(), Some(&V2Call::Wait { timeout_ms: 10_000 }));
    assert_eq!(wait_res["timed_out"], false);
    assert!(
        wait_res["message"].as_str().unwrap().contains("10000"),
        "{wait_res}"
    );

    for bad_ms in [-1_i64, 3_600_001] {
        let bad_wait = bridge
            .call(
                ctx(),
                "wait_agent",
                json!({"timeout_ms": bad_ms}),
                "c-wait-bad",
            )
            .await;
        assert!(!bad_wait.ok);
        let body: Value = serde_json::from_str(&bad_wait.prompt_text).unwrap();
        assert_eq!(body["error"], "invalid_arguments");
    }

    // list_agents exceeding MAX_DISPLAY_BYTES returns result_too_large with narrower path_prefix hint.
    let huge_rows: Vec<AgentListRow> = (0..10)
        .map(|i| AgentListRow {
            agent_name: format!("/root/n{i}_{}", "x".repeat(2000)),
            agent_status: AgentStatus::Completed,
        })
        .collect();
    *fake.list.lock().unwrap() = AgentListResult { agents: huge_rows };
    let too_large = bridge
        .call(ctx(), "list_agents", json!({}), "c-list-big")
        .await;
    assert!(!too_large.ok);
    assert_eq!(too_large.summary, "result_too_large");
    let too_large_body: Value = serde_json::from_str(&too_large.prompt_text).unwrap();
    assert_eq!(too_large_body["error"], "result_too_large");
    assert!(
        too_large_body["message"]
            .as_str()
            .unwrap()
            .contains("path_prefix"),
        "{too_large_body}"
    );

    // NotResumable(reason) surfaces specific cause.
    let no_creds = bridge
        .call(
            ctx(),
            "send_agent_message",
            json!({"target": "no_creds", "message": "wake", "mode": "steer"}),
            "c-send-nocreds",
        )
        .await;
    assert!(!no_creds.ok);
    assert_eq!(no_creds.summary, "not_resumable");
    let no_creds_body: Value = serde_json::from_str(&no_creds.prompt_text).unwrap();
    assert_eq!(no_creds_body["error"], "not_resumable");
    assert!(
        no_creds_body["message"]
            .as_str()
            .unwrap()
            .contains("credential_missing"),
        "{no_creds_body}"
    );

    // NameConflict surfaces name_conflict.
    let conflict = bridge
        .call(
            ctx(),
            "spawn_agent",
            json!({"task_name": "conflict", "message": "dup"}),
            "c-spawn-conflict",
        )
        .await;
    assert!(!conflict.ok);
    assert_eq!(conflict.summary, "name_conflict");
}

#[tokio::test]
async fn tool_scope_intersection_restricts_definitions_and_calls() {
    use std::collections::BTreeSet;
    use tools::{ToolScope, TransferError, V2_AGENT_COORDINATION_TOOLS};

    let scoped = ToolBridge::mvp()
        .with_tool_scope(ToolScope::AllowSet(BTreeSet::from(["read_file".into()])));
    let names: Vec<String> = scoped
        .tool_definitions()
        .into_iter()
        .map(|s| s.name)
        .collect();
    assert_eq!(names, vec!["read_file".to_string()]);
    assert!(scoped.snapshot().get("bash").is_none());
    let blocked = scoped
        .call(ctx(), "bash", json!({"command": "echo hi"}), "c-scoped")
        .await;
    assert!(!blocked.ok);
    assert!(
        blocked.prompt_text.contains("unknown") || blocked.prompt_text.contains("not allowed"),
        "{}",
        blocked.prompt_text
    );

    let no_coord = ToolScope::All.without_coordination();
    for name in V2_AGENT_COORDINATION_TOOLS {
        assert!(!no_coord.allows(name), "{name} must be excluded");
    }
    assert!(no_coord.allows("read_file"));
    let allow_no_coord = ToolScope::AllowSet(BTreeSet::from([
        "read_file".into(),
        "spawn_agent".into(),
    ]))
    .without_coordination();
    assert!(allow_no_coord.allows("read_file"));
    assert!(!allow_no_coord.allows("spawn_agent"));

    // Foreground-only bash mode: no panic, strips block_until_ms, removes get_task_output/kill_task,
    // rejects block_until_ms in run, and rejects transfer().
    let fg_bridge = ToolBridge::mvp().with_can_background_bash(false);
    let fg_defs = fg_bridge.tool_definitions();
    let fg_names: Vec<&str> = fg_defs.iter().map(|s| s.name.as_str()).collect();
    assert!(fg_names.contains(&"bash"));
    assert!(!fg_names.contains(&"get_task_output"));
    assert!(!fg_names.contains(&"kill_task"));
    let bash_spec = fg_defs.iter().find(|s| s.name == "bash").unwrap();
    let bash_props = properties(&bash_spec.parameters);
    assert!(
        !bash_props.contains_key("block_until_ms"),
        "block_until_ms must be omitted: {bash_props:?}"
    );
    assert!(
        !bash_spec.description.contains("block_until_ms"),
        "description must omit background hints: {}",
        bash_spec.description
    );
    assert!(
        !bash_props["timeout"]["description"]
            .as_str()
            .unwrap_or("")
            .contains("background"),
        "{:?}",
        bash_props["timeout"]
    );
    let get_out = fg_bridge
        .call(ctx(), "get_task_output", json!({"task_ids": ["t1"]}), "c-out")
        .await;
    assert!(!get_out.ok);
    let kill_res = fg_bridge
        .call(ctx(), "kill_task", json!({"task_id": "t1"}), "c-kill")
        .await;
    assert!(!kill_res.ok);
    let bg_arg = fg_bridge
        .call(
            ctx(),
            "bash",
            json!({"command": "echo hi", "block_until_ms": 0}),
            "c-bg-arg",
        )
        .await;
    assert!(!bg_arg.ok);
    assert_eq!(
        fg_bridge.bash.transfer().await,
        Err(TransferError::Other(
            "background bash is disabled for this role".into()
        ))
    );
}

