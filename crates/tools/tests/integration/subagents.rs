use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use tools::{
    is_auto_allow, SubagentError, ToolBridge, ToolContext, ToolRunResult, AGENT_COORDINATION_TOOLS,
    MAX_DISPLAY_BYTES,
};

fn ctx() -> ToolContext {
    ToolContext::new(std::path::PathBuf::from("."), CancellationToken::new())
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

#[tokio::test]
async fn mvp_bridge_auto_allow_and_child_file_op_lock_share_parent() {
    for name in AGENT_COORDINATION_TOOLS {
        assert!(is_auto_allow(name), "{name} should be auto-allowed");
    }
    for legacy in [
        "spawn_subagent",
        "send_subagent_message",
        "wait_subagent",
        "interrupt_subagent",
        "list_subagents",
    ] {
        assert!(!is_auto_allow(legacy), "{legacy} should be removed");
    }
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("edit_file"));

    let bare = ToolBridge::mvp();
    let bare_names: Vec<String> = bare
        .tool_definitions()
        .into_iter()
        .map(|spec| spec.name)
        .collect();
    for name in AGENT_COORDINATION_TOOLS {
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
    assert!(bare.agent_control().is_none());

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
}

#[test]
fn delegation_defaults_preserve_user_and_tool_precedence() {
    let policy = tools::SpawnAgentTool::DELEGATION_POLICY;
    for rule in [
        "Never delegate or wait against an explicit prohibition",
        "Honor explicit user requests to delegate or wait",
        "search locally first",
        "up to 3 queries",
        "under about 30 lines",
        "Keep blocking work local",
        "in parallel in the same turn",
        "disjoint write scopes",
        "Do not serialize them or idle",
        "meaningful non-overlapping work",
        "Do not peek at their intermediate work, predict their results, or relaunch the same task",
        "Check status or redirect as needed",
        "Wait only when your next step is blocked on a result or the user asks you to wait",
        "Set `agent_type` to the requested role",
        "keep `agent_type` and omit `model` and `fork_turns`",
        "Never switch roles to bypass a model restriction",
        "most specific listed role",
        "omit `agent_type` to use the default role",
        "Reuse the same agent",
        "self-contained task",
        "Verify and integrate results",
    ] {
        assert!(policy.contains(rule), "{rule}");
    }
    assert!(!policy.contains("tool_search"));
    assert!(!tools::SpawnAgentTool::DESCRIPTION.contains(policy));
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
    let reviewer = build.child("reviewer-correctness").unwrap();
    assert_eq!(reviewer, build.resolve("reviewer-correctness").unwrap());
    assert_eq!(
        reviewer,
        AgentPath::parse_absolute("/root/build/reviewer-correctness").unwrap()
    );
    assert_ne!(reviewer, build.child("reviewer_correctness").unwrap());
    for valid_hyphenated in [
        "a-1",
        "fe-1",
        "be-1",
        "db-1",
        "dead-beef",
        "agent-tests",
        "agent-review",
        "agent-db",
    ] {
        let child = build.child(valid_hyphenated).unwrap();
        assert_eq!(child, build.resolve(valid_hyphenated).unwrap());
    }
    for non_path_id in [
        "agent-123",
        "agent-a1b2c3d4",
        "agent-deadbeef",
        "0193a2b4-1234-7000-8000-000000000001",
        "0193a2b4-1234",
    ] {
        assert!(
            matches!(build.child(non_path_id), Err(PathError::InvalidPath(_))),
            "{non_path_id}"
        );
        assert!(
            matches!(build.resolve(non_path_id), Err(PathError::NonPathId)),
            "{non_path_id}"
        );
    }
    for invalid in ["-review", "review-", "review--tests"] {
        assert!(build.child(invalid).is_err(), "{invalid}");
    }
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
async fn coordination_tools_validate_args_and_wait_bounds() {
    use tools::{
        AgentControl, AgentInterruptResult, AgentListResult, AgentListRow, AgentMessageMode,
        AgentSendResult, AgentSnapshot, AgentSpawnResult, AgentStatus, AgentWaitResult, ForkTurns,
        KillOutcome, TaskLogPage, TaskRecordSnapshot, TreeCleanupReport, WaitBounds,
        AGENT_COORDINATION_TOOLS,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum RecordedCall {
        Spawn {
            task_name: String,
            message: String,
            agent_type: Option<String>,
            fork_turns: Option<ForkTurns>,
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
        calls: Mutex<Vec<RecordedCall>>,
        list: Mutex<AgentListResult>,
        wait: Mutex<AgentWaitResult>,
    }

    impl FakeAgentControl {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                list: Mutex::new(AgentListResult {
                    resumable_path: None,
                    agents: vec![AgentListRow {
                        agent_name: "/root/build".into(),
                        agent_status: AgentStatus::Completed,
                        last_turn_id: None,
                        last_message: None,
                        truncated: None,
                    }],
                }),
                wait: Mutex::new(AgentWaitResult {
                    message: "child finished".into(),
                    timed_out: false,
                }),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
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
            fork_turns: Option<ForkTurns>,
            model: Option<&str>,
            reasoning_effort: Option<&str>,
            caller_turn_id: Option<&str>,
            caller_call_id: &str,
            _cancel: &CancellationToken,
        ) -> Result<AgentSpawnResult, SubagentError> {
            self.calls.lock().unwrap().push(RecordedCall::Spawn {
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
            self.calls.lock().unwrap().push(RecordedCall::Send {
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
            cancel: &CancellationToken,
        ) -> Result<AgentInterruptResult, SubagentError> {
            if cancel.is_cancelled() {
                return Err(SubagentError::Cancelled);
            }
            self.calls.lock().unwrap().push(RecordedCall::Interrupt {
                target: target.to_string(),
                caller_turn_id: caller_turn_id.map(str::to_string),
                caller_call_id: caller_call_id.to_string(),
            });
            Ok(AgentInterruptResult {
                dropped_followups: 2,
                previous_status: AgentStatus::Running,
            })
        }

        async fn list_agents(
            &self,
            path_prefix: Option<&str>,
        ) -> Result<AgentListResult, SubagentError> {
            self.calls.lock().unwrap().push(RecordedCall::List {
                path_prefix: path_prefix.map(str::to_string),
            });
            Ok(self.list.lock().unwrap().clone())
        }

        async fn wait_agent(
            &self,
            timeout_ms: u64,
            _cancel: &CancellationToken,
        ) -> Result<AgentWaitResult, SubagentError> {
            self.calls
                .lock()
                .unwrap()
                .push(RecordedCall::Wait { timeout_ms });
            Ok(self.wait.lock().unwrap().clone())
        }

        async fn terminate_agent(
            &self,
            _target_path: &str,
        ) -> Result<TreeCleanupReport, SubagentError> {
            Ok(TreeCleanupReport::default())
        }

        async fn shutdown_descendants(&self) -> Result<TreeCleanupReport, SubagentError> {
            Ok(TreeCleanupReport::default())
        }

        async fn snapshots(&self) -> Result<Vec<AgentSnapshot>, SubagentError> {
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

    for name in AGENT_COORDINATION_TOOLS {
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
    let spawn_spec = defs.iter().find(|s| s.name == "spawn_agent").unwrap();
    assert!(!properties(&spawn_spec.parameters).contains_key("description"));
    assert!(!properties(&spawn_spec.parameters).contains_key("model"));
    let fork = &properties(&spawn_spec.parameters)["fork_turns"]["description"];
    assert!(fork.as_str().unwrap().contains("no parent history"));
    let mut graded = spawn_spec.parameters.clone();
    tools::SpawnAgentTool::set_model_grades(&mut graded, true);
    let schema = graded.to_string();
    for name in ["explorer", "reviewer"] {
        assert!(!spawn_spec.description.contains(name));
        assert!(!schema.contains(name));
    }
    assert!(schema.contains("configured model or grade"));
    let wait = defs.iter().find(|s| s.name == "wait_agent").unwrap();
    assert!(wait.description.contains("interrupt /root only"));
    assert!(wait.description.contains("longer wait over polling"));
    assert!(wait
        .description
        .contains("timeout does not mean the child finished"));
    assert!(wait
        .description
        .contains("does not wait for background Bash"));
    let send_spec = defs
        .iter()
        .find(|s| s.name == "send_agent_message")
        .expect("send_agent_message");
    assert!(send_spec.description.contains("share one turn"));
    let list_spec = defs.iter().find(|s| s.name == "list_agents").unwrap();
    assert!(list_spec.description.contains("resumable_path"));
    assert!(required_names(&send_spec.parameters).contains(&"mode".to_string()));
    assert!(properties(&send_spec.parameters)["mode"]
        .get("default")
        .is_none());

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

    // Explicit blank fork_turns is rejected with invalid_arguments, while omitted defaults to All.
    for bad in ["", " \t "] {
        let blank_fork = bridge
            .call(
                ctx().with_turn_id(Some("turn-7".into())),
                "spawn_agent",
                json!({
                    "task_name": "build",
                    "message": "run tests",
                    "fork_turns": bad,
                }),
                "c-spawn-blank-fork",
            )
            .await;
        assert!(!blank_fork.ok, "blank fork_turns {bad:?} must fail");
        assert_eq!(blank_fork.summary, "invalid_arguments", "{bad:?}");
    }
    assert_eq!(fake.calls().len(), before);

    // Reject any explicit model (including "inherit" or blank) when fork_turns is explicitly "all".
    for bad_model in ["gpt-5", "inherit", "  ", ""] {
        let all_with_model = bridge
            .call(
                ctx().with_turn_id(Some("turn-7".into())),
                "spawn_agent",
                json!({
                    "task_name": "build",
                    "message": "run tests",
                    "fork_turns": "all",
                    "model": bad_model,
                }),
                "c-spawn-all-model",
            )
            .await;
        assert!(
            !all_with_model.ok,
            "fork_turns=all with model={bad_model:?} must fail"
        );
        assert_eq!(all_with_model.summary, "invalid_arguments", "{bad_model:?}");
    }
    assert_eq!(fake.calls().len(), before);

    // Omitting a parameter from the schema must also be enforced at dispatch.
    for model in ["small", "default", "some-provider/real-model", "  "] {
        let result = bridge
            .call(
                ctx(),
                "spawn_agent",
                json!({
                    "task_name": "build", "message": "test", "fork_turns": "none", "model": model
                }),
                "c-no-grades",
            )
            .await;
        assert_eq!(result.summary, "invalid_arguments");
    }
    assert_eq!(fake.calls().len(), before);

    // spawn_agent trims optional string fields and forwards omitted fork_turns as None.
    let spawn_res = parse_success(
        &bridge
            .call(
                ctx().with_turn_id(Some("turn-7".into())),
                "spawn_agent",
                json!({
                    "task_name": "build",
                    "message": "run tests",
                    "agent_type": "   ",
                    "reasoning_effort": " "
                }),
                "c-spawn-1",
            )
            .await,
    );
    assert_eq!(spawn_res, json!({"task_name": "/root/build"}));
    assert_eq!(
        fake.calls().last(),
        Some(&RecordedCall::Spawn {
            task_name: "build".into(),
            message: "run tests".into(),
            agent_type: None,
            fork_turns: None,
            model: None,
            reasoning_effort: None,
            caller_turn_id: Some("turn-7".into()),
            caller_call_id: "c-spawn-1".into(),
        })
    );

    for task_name in [
        "reviewer-correctness",
        "reviewer-tests",
        "reviewer-architecture",
    ] {
        let result = bridge
            .call(
                ctx(),
                "spawn_agent",
                json!({"task_name": task_name, "message": "inspect"}),
                task_name,
            )
            .await;
        assert_eq!(
            parse_success(&result),
            json!({"task_name": format!("/root/{task_name}")})
        );
    }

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
        Some(&RecordedCall::Spawn {
            task_name: "review".into(),
            message: "inspect".into(),
            agent_type: Some("explorer".into()),
            fork_turns: Some(ForkTurns::None),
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
    *fake.list.lock().unwrap() = AgentListResult {
        agents: Vec::new(),
        resumable_path: Some("/root/build".into()),
    };
    let unloaded = bridge
        .call(
            ctx(),
            "list_agents",
            json!({"path_prefix":"build"}),
            "c-list-unloaded",
        )
        .await;
    assert_eq!(
        parse_success(&unloaded),
        json!({"agents": [], "resumable_path": "/root/build"})
    );

    // list_agents with non-path IDs (UUID or agent-123) returns not_found, while malformed paths return invalid_arguments.
    let list_calls_before = fake.calls().len();
    for non_path_prefix in ["550e8400-e29b-41d4-a716-446655440000", "agent-123"] {
        let non_path_list = bridge
            .call(
                ctx(),
                "list_agents",
                json!({"path_prefix": non_path_prefix}),
                "c-list-nonpath",
            )
            .await;
        assert!(!non_path_list.ok, "{non_path_prefix}");
        assert_eq!(non_path_list.summary, "not_found", "{non_path_prefix}");
        let err_body: Value = serde_json::from_str(&non_path_list.prompt_text).unwrap();
        assert_eq!(
            err_body["error"], "not_found",
            "{non_path_prefix}: {err_body}"
        );
    }
    for malformed_prefix in ["/other/foo", "/root//bar"] {
        let bad_list = bridge
            .call(
                ctx(),
                "list_agents",
                json!({"path_prefix": malformed_prefix}),
                "c-list-badpath",
            )
            .await;
        assert!(!bad_list.ok, "{malformed_prefix}");
        assert_eq!(bad_list.summary, "invalid_arguments", "{malformed_prefix}");
        let err_body: Value = serde_json::from_str(&bad_list.prompt_text).unwrap();
        assert_eq!(
            err_body["error"], "invalid_arguments",
            "{malformed_prefix}: {err_body}"
        );
    }
    assert_eq!(fake.calls().len(), list_calls_before);

    let interrupt = defs
        .iter()
        .find(|spec| spec.name == "interrupt_agent")
        .unwrap();
    assert_eq!(properties(&interrupt.parameters).len(), 1);
    assert_eq!(
        properties(&interrupt.parameters)["target"]["description"],
        "Your direct child's relative or canonical path, excluding yourself and '/root'."
    );
    assert_eq!(
        interrupt.description,
        "Only a direct parent may interrupt a child's turn. \
         This call fails if the child has active commands. \
         It cannot stop the child's tasks or transfer ownership. \
         It drops pending `queue` and `steer` messages, keeps notes and state, \
         and returns `previous_status` and `dropped_followups`."
    );
    let summary = tools::truncate_deferred_summary(&interrupt.description);
    assert!(summary.contains("Only a direct parent may interrupt"));
    assert!(summary.contains("active commands"));
    assert!(summary.contains("cannot stop the child's tasks or transfer ownership"));
    // interrupt_agent exact shape & cancellation token propagation.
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
    assert_eq!(
        int_res,
        json!({"previous_status": "running", "dropped_followups": 2})
    );

    let cancelled_ctx = ctx();
    cancelled_ctx.cancel.cancel();
    let cancelled_int = bridge
        .call(
            cancelled_ctx,
            "interrupt_agent",
            json!({"target": "/root/build"}),
            "c-int-cancelled",
        )
        .await;
    assert!(
        !cancelled_int.ok && cancelled_int.prompt_text.to_lowercase().contains("cancel"),
        "interrupt_agent must propagate ctx.cancel to AgentControl: {cancelled_int:?}"
    );

    // wait_agent clamps < min_ms (500 -> 10_000) and rejects out of bounds.
    let wait_res = parse_success(
        &bridge
            .call(ctx(), "wait_agent", json!({"timeout_ms": 500}), "c-wait-1")
            .await,
    );
    assert_eq!(
        fake.calls().last(),
        Some(&RecordedCall::Wait { timeout_ms: 10_000 })
    );
    assert_eq!(wait_res["timed_out"], false);
    assert!(
        wait_res["message"].as_str().unwrap().contains("10000"),
        "{wait_res}"
    );

    let calls_before_invalid_wait = fake.calls().len();
    let obsolete_arg = bridge
        .call(
            ctx(),
            "wait_agent",
            json!({"timeout_ms": 10_000, "wait_for_messages": true}),
            "c-wait-obsolete-arg",
        )
        .await;
    assert!(!obsolete_arg.ok, "{obsolete_arg:?}");
    assert_eq!(fake.calls().len(), calls_before_invalid_wait);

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

    // list_agents exceeding LIST_AGENTS_MAX_RESPONSE_BYTES (64 KiB) returns result_too_large with narrower path_prefix hint.
    let huge_rows: Vec<AgentListRow> = (0..40)
        .map(|i| AgentListRow {
            agent_name: format!("/root/n{i}_{}", "x".repeat(2000)),
            agent_status: AgentStatus::Completed,
            last_turn_id: None,
            last_message: None,
            truncated: None,
        })
        .collect();
    *fake.list.lock().unwrap() = AgentListResult {
        agents: huge_rows,
        resumable_path: None,
    };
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

    // Oversized invalid arguments must produce valid capped JSON <= MAX_DISPLAY_BYTES.
    let huge = "x".repeat(MAX_DISPLAY_BYTES + 4_096);
    let bad = bridge
        .call(
            ctx(),
            "send_agent_message",
            json!({"target": format!("BAD_{huge}"), "message": "hi", "mode": "note"}),
            "c-huge-invalid",
        )
        .await;
    assert!(!bad.ok);
    assert!(
        bad.prompt_text.len() <= MAX_DISPLAY_BYTES,
        "error output len {} exceeds MAX_DISPLAY_BYTES {}",
        bad.prompt_text.len(),
        MAX_DISPLAY_BYTES
    );
    let parsed: serde_json::Value =
        serde_json::from_str(&bad.prompt_text).expect("capped error_json must stay valid JSON");
    assert_eq!(parsed["error"], "invalid_arguments");
    assert!(parsed["message"].as_str().is_some());

    // 32-hex lowercase task_name without hyphens resolves relative to /root.
    let resolved = tools::AgentPath::resolve(
        &tools::AgentPath::root(),
        "0123456789abcdef0123456789abcdef",
    )
    .expect("32-hex bare task_name without hyphens must resolve relative to /root");
    assert_eq!(resolved.as_str(), "/root/0123456789abcdef0123456789abcdef");
}

#[tokio::test]
async fn tool_scope_intersection_restricts_definitions_and_calls() {
    use std::collections::BTreeSet;
    use tools::{ToolScope, AGENT_COORDINATION_TOOLS};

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
    for name in AGENT_COORDINATION_TOOLS {
        assert!(!no_coord.allows(name), "{name} must be excluded");
    }
    assert!(no_coord.allows("read_file"));
    let allow_no_coord =
        ToolScope::AllowSet(BTreeSet::from(["read_file".into(), "spawn_agent".into()]))
            .without_coordination();
    assert!(allow_no_coord.allows("read_file"));
    assert!(!allow_no_coord.allows("spawn_agent"));

    // Foreground-only bash mode: no panic, strips block_until_ms, removes get_task_output/kill_task,
    // rejects block_until_ms in run.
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
        .call(
            ctx(),
            "get_task_output",
            json!({"task_ids": ["t1"]}),
            "c-out",
        )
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

    // ToolLookupError distinguishes disallowed, unavailable (absent after refresh), and unknown tools.
    let declared = BTreeSet::from([
        "read_file".to_string(),
        "bash".to_string(),
        "docs__gone".to_string(),
    ]);
    let scoped_inherited = ToolBridge::mvp()
        .with_tool_scope(ToolScope::AllowSet(BTreeSet::from([
            "read_file".into(),
            "docs__gone".into(),
        ])))
        .with_inherited_declared_names(Some(declared));
    let snap = scoped_inherited.snapshot();
    assert!(snap.resolve_allowed("read_file").is_ok());
    assert_eq!(
        snap.resolve_allowed("bash").unwrap_err(),
        tools::ToolLookupError::Disallowed {
            name: "bash".into()
        }
    );
    assert_eq!(
        snap.resolve_allowed("docs__gone").unwrap_err(),
        tools::ToolLookupError::Unavailable {
            name: "docs__gone".into()
        }
    );
    assert_eq!(
        snap.resolve_allowed("does_not_exist").unwrap_err(),
        tools::ToolLookupError::Unknown {
            name: "does_not_exist".into()
        }
    );
}

#[test]
fn bg_contract_detach_matrix_role_schema() {
    for allowed in [false, true] {
        let bridge = ToolBridge::mvp().with_can_background_bash(allowed);
        let defs = bridge.tool_definitions();
        let bash = defs.iter().find(|spec| spec.name == "bash").unwrap();
        for key in ["if", "then"] {
            assert!(bash.parameters.get(key).is_none(), "{key}");
        }
        let props = properties(&bash.parameters);
        assert_eq!(props.contains_key("block_until_ms"), allowed);
        assert!(!props.contains_key("detach"));
        assert!(!required_names(&bash.parameters).contains(&"detach".to_string()));
    }
}
