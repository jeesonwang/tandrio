use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use nanobuild_tools::{
    grant_for, is_auto_allow, is_edit_tool, resolve_path, AtomicPermission, PermissionDecision,
    PermissionHandle, Tool, ToolBridge, ToolContext, ToolRunResult,
};

struct PingTool;

#[derive(Deserialize)]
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

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "n": { "type": "integer" } },
            "required": ["n"]
        })
    }

    async fn run(&self, _ctx: &ToolContext, args: Self::Args) -> Self::Output {
        ToolRunResult {
            ok: true,
            prompt_text: format!("pong-{}", args.n),
            summary: format!("pong-{}", args.n),
        }
    }
}

struct ContextProbeTool;

#[derive(Deserialize)]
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

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }

    async fn run(&self, ctx: &ToolContext, _args: Self::Args) -> Self::Output {
        ToolRunResult {
            ok: true,
            prompt_text: format!(
                "{}|cancelled={}",
                ctx.cwd.display(),
                ctx.cancel.is_cancelled()
            ),
            summary: "context".into(),
        }
    }
}

fn test_ctx() -> ToolContext {
    ToolContext {
        cwd: PathBuf::from("."),
        cancel: CancellationToken::new(),
        output: None,
    }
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
            ToolContext {
                cwd: PathBuf::from("/tmp/session-a"),
                cancel,
                output: None,
            },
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
    assert!(is_auto_allow("await_bash"));
    assert!(!is_auto_allow("bash"));
    assert!(!is_auto_allow("write_file"));
    assert!(!is_auto_allow("search_replace"));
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
    assert!(is_edit_tool("search_replace"));
    assert!(!is_edit_tool("bash"));
    assert!(!is_edit_tool("read_file"));
}

#[test]
fn grant_for_write_path_is_stable_after_create() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let args = serde_json::json!({"path": "nested/new.txt"});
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
