use std::path::{Path, PathBuf};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use tools::{
    grant_for, is_auto_allow, is_edit_tool, resolve_path, AtomicPermission, PermissionDecision,
    PermissionHandle, Tool, ToolBridge, ToolContext, ToolRunResult,
};

struct PingTool;

#[derive(Deserialize, JsonSchema)]
struct PingArgs {
    n: u32,
}

#[async_trait]
impl Tool for PingTool {
    type Args = PingArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "ping"
    }

    fn description(&self) -> &'static str {
        "ping"
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        ToolRunResult::new(true, format!("pong-{}", args.n), format!("pong-{}", args.n))
    }
}

struct ContextProbeTool;

#[derive(Deserialize, JsonSchema)]
struct EmptyArgs {}

#[async_trait]
impl Tool for ContextProbeTool {
    type Args = EmptyArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "context_probe"
    }

    fn description(&self) -> &'static str {
        "probe tool context"
    }

    async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        ToolRunResult::new(
            true,
            format!(
                "{}|cancelled={}",
                ctx.cwd.display(),
                ctx.cancel.is_cancelled()
            ),
            "context",
        )
    }
}

fn test_ctx() -> ToolContext {
    ToolContext::new(PathBuf::from("."), CancellationToken::new())
}

#[tokio::test]
async fn definitions_and_call_share_registry() {
    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let defs = bridge.tool_definitions();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].name, "ping");
    let out = bridge
        .call(test_ctx(), "ping", serde_json::json!({"n": 2}), "c1")
        .await;
    assert!(out.ok);
    assert_eq!(out.prompt_text, "pong-2");
}

#[tokio::test]
async fn unknown_tool_and_bad_args_are_errors() {
    let bridge = ToolBridge::new();
    let unknown = bridge
        .call(test_ctx(), "nope", serde_json::json!({}), "c1")
        .await;
    assert!(!unknown.ok);
    assert!(unknown.prompt_text.contains("unknown tool"));

    let mut bridge = ToolBridge::new();
    bridge.register(PingTool);
    let bad = bridge
        .call(test_ctx(), "ping", serde_json::json!({"n": "x"}), "c1")
        .await;
    assert!(!bad.ok);
    assert!(bad.prompt_text.contains("invalid arguments"));
}

#[tokio::test]
async fn call_forwards_cwd_and_turn_cancel_context() {
    // ContextProbeTool 的 run() 把 ctx.cwd 与 ctx.cancel.is_cancelled() 写入 prompt_text。
    let mut bridge = ToolBridge::new();
    bridge.register(ContextProbeTool);
    let cancel = CancellationToken::new();
    cancel.cancel();
    let out = bridge
        .call(
            ToolContext::new(PathBuf::from("/tmp/session-a"), cancel),
            "context_probe",
            serde_json::json!({}),
            "c-context",
        )
        .await;
    assert_eq!(out.prompt_text, "/tmp/session-a|cancelled=true");
}

#[test]
fn auto_allow_names() {
    assert!(is_auto_allow("read_file"));
    assert!(is_auto_allow("list_dir"));
    assert!(is_auto_allow("grep"));
    assert!(is_auto_allow("get_task_output"));
    assert!(is_auto_allow("kill_task"));
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("edit_file"));
}

#[test]
fn resolve_path_absolute_and_relative() {
    let cwd = Path::new("/tmp/proj");
    assert_eq!(
        resolve_path(cwd, "src/a.rs"),
        PathBuf::from("/tmp/proj/src/a.rs")
    );
    assert_eq!(
        resolve_path(cwd, "/etc/passwd"),
        PathBuf::from("/etc/passwd")
    );
}

#[test]
fn is_edit_tool_write_and_replace_only() {
    assert!(is_edit_tool("write_file"));
    assert!(is_edit_tool("edit_file"));
    assert!(!is_edit_tool("delete_file"));
    assert!(!is_edit_tool("bash"));
    assert!(!is_edit_tool("read_file"));
}

#[test]
fn grant_for_write_path_is_stable_after_create() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let args = serde_json::json!({"file_path": "nested/new.txt"});
    let before = grant_for(cwd, "write_file", &args).unwrap();
    std::fs::create_dir_all(cwd.join("nested")).unwrap();
    std::fs::write(cwd.join("nested/new.txt"), "x").unwrap();
    let after = grant_for(cwd, "write_file", &args).unwrap();
    assert_eq!(before, after);
}

#[tokio::test]
async fn permission_bypass_and_set() {
    let p = AtomicPermission::deny_by_default();
    assert!(!p.bypass());
    assert_eq!(
        p.request("bash", "ls", None).await,
        PermissionDecision::Deny
    );
    p.set_bypass(true);
    assert!(p.bypass());
}

#[tokio::test]
async fn foreground_bash_timeout_and_cancel_unregister_the_process() {
    let bridge = ToolBridge::new();
    let state = std::sync::Arc::new(std::sync::Mutex::new(tools::ShellState::new(
        std::env::temp_dir(),
    )));
    let bash_tool = tools::implementations::bash::BashTool::new(
        std::sync::Arc::clone(&bridge.bash),
        std::sync::Arc::clone(&state),
        std::sync::Arc::clone(&bridge.tasks),
    );

    // Cancel test
    let cancel = CancellationToken::new();
    let cancel_trigger = cancel.clone();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-cancel-1");
    let handle = tokio::spawn({
        let tool = tools::implementations::bash::BashTool::new(
            std::sync::Arc::clone(&bridge.bash),
            std::sync::Arc::clone(&state),
            std::sync::Arc::clone(&bridge.tasks),
        );
        async move {
            tool.run(
                &ctx,
                tools::implementations::bash::BashArgs {
                    command: "sleep 30".into(),
                    description: None,
                    timeout: None,
                    block_until_ms: None,
                },
            )
            .await
        }
    });

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while bridge.bash.active_calls().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("foreground command must start");
    cancel_trigger.cancel();
    let res = handle.await.expect("join");
    assert!(!res.ok);
    assert!(bridge.bash.active_calls().is_empty());

    // Timeout test
    let cancel = CancellationToken::new();
    let ctx = ToolContext::new(std::env::temp_dir(), cancel).with_call_id("call-timeout-1");
    let res = bash_tool
        .run(
            &ctx,
            tools::implementations::bash::BashArgs {
                command: "sleep 30".into(),
                description: None,
                timeout: Some(50),
                block_until_ms: None,
            },
        )
        .await;
    assert!(!res.ok);
    assert!(bridge.bash.active_calls().is_empty());
}

#[tokio::test]
async fn foreground_only_bash_rejects_block_until_ms() {
    let bridge = ToolBridge::mvp().with_can_background_bash(false);
    assert!(!bridge.can_background_bash());
    let out = bridge
        .call(
            test_ctx(),
            "bash",
            serde_json::json!({"command": "echo fg_ok"}),
            "c-fg-only",
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.prompt_text.contains("fg_ok"), "{}", out.prompt_text);

    let bg = bridge
        .call(
            test_ctx(),
            "bash",
            serde_json::json!({"command": "echo no_bg", "block_until_ms": 50}),
            "c-fg-no-bg",
        )
        .await;
    assert!(!bg.ok);
    assert!(bg.prompt_text.contains("disabled"), "{}", bg.prompt_text);
}

#[test]
fn concurrent_foreground_cancellation_slots_are_independent() {
    let registry = tools::BashRegistry::new();
    // Arm two concurrent cancellation slots and verify disarm + kill isolation.
    let (gen1, tok1) = registry.arm();
    let (gen2, tok2) = registry.arm();
    assert!(!tok1.is_cancelled());
    assert!(!tok2.is_cancelled());

    registry.disarm(gen1);
    assert!(!tok1.is_cancelled());
    assert!(!tok2.is_cancelled());

    registry.kill();
    assert!(!tok1.is_cancelled(), "disarmed slot must not be cancelled");
    assert!(tok2.is_cancelled(), "armed slot must be cancelled");

    registry.disarm(gen2);

    let (gen3, tok3) = registry.arm();
    let (gen4, tok4) = registry.arm();
    registry.kill();
    assert!(tok3.is_cancelled(), "both armed slots must be cancelled");
    assert!(tok4.is_cancelled(), "both armed slots must be cancelled");
    registry.disarm(gen3);
    registry.disarm(gen4);
}

#[tokio::test]
async fn bg_contract_detach_matrix_preflight_and_deferred() {
    use serde_json::json;
    let bridge = ToolBridge::mvp()
        .with_tools_config(tools::ToolsConfig::default().with_eager(["tool_call", "tool_search"]));
    let snapshot = bridge.snapshot();
    let registered = snapshot.get("bash").unwrap();
    let ctx = test_ctx().with_tool_snapshot(snapshot.clone());
    for value in [
        json!(true),
        json!(false),
        json!(1),
        json!("true"),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let args = json!({"command":"true","detach":value,"block_until_ms":0});
        assert!(registered.prepare_access(&ctx.cwd, args.clone()).is_err());
        assert!(!bridge.call(ctx.clone(), "bash", args, "invalid").await.ok);
    }
    for ms in [json!(-1), json!("bad"), json!(true)] {
        let args = json!({"command":"true","block_until_ms":ms});
        assert!(registered.prepare_access(&ctx.cwd, args).is_err());
    }
    let invalid = json!({"command":"true","detach":true,"block_until_ms":null});
    assert!(registered.prepare_access(&ctx.cwd, invalid).is_err());
    let args = json!({"command":"true","block_until_ms":0});
    let search = bridge
        .call(
            ctx.clone(),
            "tool_search",
            json!({"query":"select:bash"}),
            "search",
        )
        .await;
    assert!(search.ok, "{}", search.prompt_text);
    let invalid = tools::resolve_deferred_tool_call(
        &snapshot,
        bridge.reviewed_declarations(),
        &json!({"name":"bash","arguments":{"command":"true","detach":true}}),
    )
    .unwrap();
    assert!(invalid
        .registered
        .prepare_access(&ctx.cwd, invalid.arguments)
        .is_err());
    let resolved = tools::resolve_deferred_tool_call(
        &snapshot,
        bridge.reviewed_declarations(),
        &json!({"name":"bash","arguments":args}),
    )
    .unwrap();
    let prepared = resolved
        .registered
        .prepare_access(&ctx.cwd, resolved.arguments)
        .unwrap();
    let tools::PreparedInvocation::ToolArgs(rebuilt) = prepared.invocation else {
        panic!("expected Bash arguments")
    };
    assert_eq!(rebuilt, args);
    let projection: serde_json::Value =
        serde_json::from_str(&registered.tool.classifier_input(&rebuilt)).unwrap();
    assert!(projection.get("detach").is_none());
    let restricted = ToolBridge::mvp().with_can_background_bash(false);
    assert!(restricted
        .snapshot()
        .get("bash")
        .unwrap()
        .prepare_access(&ctx.cwd, rebuilt.clone())
        .is_err());
    assert!(
        !restricted
            .call(ctx.clone(), "bash", rebuilt.clone(), "restricted")
            .await
            .ok
    );
    let result = resolved
        .registered
        .tool
        .call(ctx.with_call_id("deferred"), rebuilt)
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    assert!(!bridge.tasks.record_snapshots()[0].detached);
    bridge.kill_all_background().await;
}

#[test]
fn bg_p0_clock_preflight_default_matches_approval() {
    use tools::implementations::bash::BashArgs;
    let args = serde_json::json!({"command":"true"});
    let allowed = BashArgs::parse_for_role(&args, true).unwrap();
    assert_eq!(allowed.block_until_ms, Some(30_000));
    assert_eq!(
        BashArgs::parse_for_role(&args, false)
            .unwrap()
            .block_until_ms,
        None
    );
    let snapshot = ToolBridge::mvp().snapshot();
    let bash = snapshot.get("bash").unwrap().tool.definition();
    assert_eq!(
        bash.parameters["properties"]["block_until_ms"]["default"],
        30_000
    );
    assert!(bash.description.contains("10 hours"));
}

#[tokio::test]
async fn bg_p0_tool_contract_direct_and_deferred() {
    use serde_json::json;

    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    struct Counter(AtomicUsize);
    #[async_trait::async_trait]
    impl tools::CommandBackend for Counter {
        async fn spawn(
            &self,
            _: tools::CommandSpec,
            _: tokio_util::sync::CancellationToken,
        ) -> tools::BackendResult<Arc<dyn tools::CommandHandle>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(tools::BackendError::io("unexpected spawn"))
        }
    }
    let backend = Arc::new(Counter(AtomicUsize::new(0)));

    let bridge = ToolBridge::mvp_with(None, backend.clone(), tools::FileOpLock::new())
        .with_tools_config(tools::ToolsConfig::default().with_eager(["tool_call", "tool_search"]));
    let snapshot = bridge.snapshot();
    let ctx = test_ctx().with_tool_snapshot(snapshot.clone());
    assert!(
        bridge
            .call(
                ctx.clone(),
                "tool_search",
                json!({"query":"select:bash"}),
                "search"
            )
            .await
            .ok
    );
    for value in [true, false] {
        let args = json!({"command":"true","block_until_ms":0,"detach":value});
        assert!(
            !bridge
                .call(ctx.clone(), "bash", args.clone(), "direct")
                .await
                .ok
        );
        let projected =
            snapshot.project_tool_call_classifier_input(&json!({"name":"bash","arguments":args}));
        assert!(projected.text.is_empty());
        let call = tools::resolve_deferred_tool_call(
            &snapshot,
            bridge.reviewed_declarations(),
            &json!({"name":"bash","arguments":args}),
        )
        .unwrap();
        assert!(
            !call
                .registered
                .tool
                .call(ctx.clone().with_call_id("deferred"), call.arguments)
                .await
                .ok
        );
    }
    assert_eq!(backend.0.load(Ordering::SeqCst), 0);
    assert!(!snapshot
        .get("bash")
        .unwrap()
        .tool
        .definition()
        .parameters
        .to_string()
        .contains("detach"));
}
