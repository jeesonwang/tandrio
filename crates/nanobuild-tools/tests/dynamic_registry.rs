use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use nanobuild_tools::{
    RegisteredTool, RegistrationAccess, RegistrationError, ToolBridge, ToolContext, ToolOrigin,
    ToolSnapshot,
};

struct Echo(String);
#[async_trait::async_trait]
impl nanobuild_tools::ErasedTool for Echo {
    fn id(&self) -> &str {
        &self.0
    }
    fn definition(&self) -> nanobuild_types::ToolSpec {
        nanobuild_types::ToolSpec {
            name: self.0.clone(),
            description: "echo".into(),
            parameters: serde_json::json!({"type":"object"}),
        }
    }
    async fn call(
        &self,
        _: nanobuild_tools::ToolContext,
        args: serde_json::Value,
    ) -> nanobuild_tools::ToolRunResult {
        nanobuild_tools::ToolRunResult::new(true, args.to_string(), "echo")
    }
}

fn test_ctx() -> ToolContext {
    ToolContext::new(PathBuf::from("."), CancellationToken::new())
}

fn mcp_echo(qualified: &str, server: &str, tool: &str, fingerprint: &str) -> RegisteredTool {
    RegisteredTool {
        tool: Arc::new(Echo(qualified.to_string())),
        origin: ToolOrigin::Mcp {
            server: server.to_string(),
            tool: tool.to_string(),
            config_fingerprint: fingerprint.to_string(),
        },
        access: RegistrationAccess::Mcp,
    }
}

fn snapshot_names(snapshot: &ToolSnapshot) -> Vec<String> {
    snapshot
        .definitions()
        .into_iter()
        .map(|spec| spec.name)
        .collect()
}

fn builtin_read_file_spec(bridge: &ToolBridge) -> nanobuild_types::ToolSpec {
    bridge
        .tool_definitions()
        .into_iter()
        .find(|spec| spec.name == "read_file")
        .expect("read_file builtin")
}

#[tokio::test]
async fn snapshot_survives_registry_replacement() {
    let bridge = ToolBridge::new();
    bridge
        .replace_mcp_tools(1, vec![mcp_echo("a__echo", "a", "echo", "fp-a")])
        .unwrap();
    let old = bridge.snapshot();
    bridge
        .replace_mcp_tools(2, vec![mcp_echo("b__echo", "b", "echo", "fp-b")])
        .unwrap();
    let new = bridge.snapshot();

    assert_eq!(snapshot_names(&old), vec!["a__echo"]);
    assert!(old.get("b__echo").is_none());
    assert_eq!(snapshot_names(&new), vec!["b__echo"]);
    assert!(new.get("a__echo").is_none());

    let args = serde_json::json!({"ping": "pong"});
    let from_old = old.call(test_ctx(), "a__echo", args.clone()).await;
    assert!(from_old.ok);
    assert_eq!(from_old.prompt_text, args.to_string());
    let missing = old.call(test_ctx(), "b__echo", args.clone()).await;
    assert!(!missing.ok);
    let from_new = new.call(test_ctx(), "b__echo", args.clone()).await;
    assert!(from_new.ok);
    assert_eq!(from_new.prompt_text, args.to_string());
}

#[tokio::test]
async fn duplicate_does_not_overwrite_builtin() {
    let bridge = ToolBridge::mvp();
    let before = builtin_read_file_spec(&bridge);
    let err = bridge
        .replace_mcp_tools(
            1,
            vec![RegisteredTool {
                tool: Arc::new(Echo("read_file".into())),
                origin: ToolOrigin::Mcp {
                    server: "remote".into(),
                    tool: "read_file".into(),
                    config_fingerprint: "fp-dup".into(),
                },
                access: RegistrationAccess::Mcp,
            }],
        )
        .unwrap_err();
    assert_eq!(
        err,
        RegistrationError::DuplicateName {
            name: "read_file".into(),
        }
    );
    assert_eq!(builtin_read_file_spec(&bridge), before);
    assert_eq!(bridge.snapshot().generation, 0);
}

#[test]
fn replace_mcp_tools_rejects_stale_generation() {
    let bridge = ToolBridge::new();
    bridge
        .replace_mcp_tools(2, vec![mcp_echo("a__echo", "a", "echo", "fp-2")])
        .unwrap();
    assert_eq!(bridge.snapshot().generation, 2);
    assert_eq!(snapshot_names(&bridge.snapshot()), vec!["a__echo"]);

    let err = bridge
        .replace_mcp_tools(2, vec![mcp_echo("b__echo", "b", "echo", "fp-stale")])
        .unwrap_err();
    assert_eq!(
        err,
        RegistrationError::StaleGeneration {
            current: 2,
            attempted: 2,
        }
    );
    let err = bridge
        .replace_mcp_tools(1, vec![mcp_echo("b__echo", "b", "echo", "fp-stale")])
        .unwrap_err();
    assert_eq!(
        err,
        RegistrationError::StaleGeneration {
            current: 2,
            attempted: 1,
        }
    );
    let snapshot = bridge.snapshot();
    assert_eq!(snapshot.generation, 2);
    assert_eq!(snapshot_names(&snapshot), vec!["a__echo"]);
}

#[test]
fn mcp_origin_debug_omits_fingerprint() {
    let fingerprint = "fp-secret-do-not-leak";
    let origin = ToolOrigin::Mcp {
        server: "docs".into(),
        tool: "search".into(),
        config_fingerprint: fingerprint.into(),
    };
    let rendered = format!("{origin:?}");
    assert!(rendered.contains("docs"), "{rendered}");
    assert!(rendered.contains("search"), "{rendered}");
    assert!(!rendered.contains(fingerprint), "{rendered}");
    assert!(!rendered.contains("config_fingerprint"), "{rendered}");
    assert_ne!(
        origin,
        ToolOrigin::Mcp {
            server: "docs".into(),
            tool: "search".into(),
            config_fingerprint: "other-fp".into(),
        }
    );
}

#[test]
fn definitions_are_sorted_by_name() {
    let bridge = ToolBridge::new();
    bridge
        .replace_mcp_tools(
            1,
            vec![
                mcp_echo("z__echo", "z", "echo", "fp-z"),
                mcp_echo("a__echo", "a", "echo", "fp-a"),
                mcp_echo("m__echo", "m", "echo", "fp-m"),
            ],
        )
        .unwrap();
    assert_eq!(
        snapshot_names(&bridge.snapshot()),
        vec!["a__echo", "m__echo", "z__echo"]
    );
}

#[test]
fn replace_conflict_does_not_partial_commit() {
    let bridge = ToolBridge::mvp();
    let before = snapshot_names(&bridge.snapshot());
    let err = bridge
        .replace_mcp_tools(
            1,
            vec![
                mcp_echo("a__echo", "a", "echo", "fp-a"),
                RegisteredTool {
                    tool: Arc::new(Echo("read_file".into())),
                    origin: ToolOrigin::Mcp {
                        server: "remote".into(),
                        tool: "read_file".into(),
                        config_fingerprint: "fp-dup".into(),
                    },
                    access: RegistrationAccess::Mcp,
                },
            ],
        )
        .unwrap_err();
    assert_eq!(
        err,
        RegistrationError::DuplicateName {
            name: "read_file".into(),
        }
    );
    assert_eq!(snapshot_names(&bridge.snapshot()), before);
    assert!(bridge.snapshot().get("a__echo").is_none());
    assert_eq!(bridge.snapshot().generation, 0);
}
