#![cfg(unix)]

use std::os::unix::fs::symlink;
use tools::{
    PermissionPolicy, PermissionRule, PolicyVerdict, RuleAction, RuleTool, SessionPolicy,
    ToolAccess, WritePathGuard,
};

#[test]
fn remote_policy_uses_logical_paths_and_component_boundaries() {
    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = workspace.path().join("remote");
    std::fs::create_dir(&root).unwrap();
    symlink(outside.path(), root.join("project")).unwrap();
    let rules = [PermissionRule {
        action: RuleAction::Deny,
        tool: RuleTool::Read,
        pattern: Some("project/.env".into()),
    }];
    let policy = PermissionPolicy::compile(&rules)
        .unwrap()
        .with_remote_paths();
    let session = SessionPolicy {
        policy: policy.clone(),
        enforce_workspace_boundary: true,
        ..Default::default()
    };
    let guard = WritePathGuard::from_policy(&session, root.clone());
    assert!(
        guard.check(&root.join("project/note.txt")).is_ok(),
        "host symlink must not decide a remote lexical boundary"
    );
    assert!(
        guard
            .check(&workspace.path().join("remote-other/note.txt"))
            .is_err(),
        "similar sibling is outside"
    );
    assert!(
        guard.check(&root.join("../outside/note.txt")).is_err(),
        "parent traversal is outside"
    );
    assert!(
        matches!(
            policy.evaluate(&ToolAccess::Read(Some(root.join("project/.env"))), &root),
            Some(PolicyVerdict::Deny(_))
        ),
        "sensitive rule must match the remote logical path, not the local symlink target"
    );
}
