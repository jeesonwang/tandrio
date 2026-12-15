use std::path::{Path, PathBuf};

use tools::{
    evaluate_workspace_edit_fast_path, is_auto_protected_write_path, is_auto_safe_tool,
    FastPathEscalation, FastPathOutcome, PathIdentity, ToolAccess, ToolOrigin, VerifiedEditTarget,
    WorkspaceIdentity, AUTO_SAFE_TOOLS,
};

#[test]
fn auto_safe_tools_excludes_mcp_bash_edits_and_agent_messaging() {
    let expected_safe = [
        "read_file",
        "list_dir",
        "grep",
        "get_task_output",
        "kill_task",
        "load_skill",
        "todo_write",
        "ask_user",
        "tool_search",
        "list_agents",
        "wait_agent",
        "interrupt_agent",
    ];
    assert_eq!(AUTO_SAFE_TOOLS.len(), expected_safe.len());
    for name in expected_safe {
        assert!(
            is_auto_safe_tool(name),
            "expected {name} to be in AUTO_SAFE_TOOLS"
        );
    }

    for excluded in [
        "bash",
        "write_file",
        "edit_file",
        "spawn_agent",
        "send_agent_message",
        "tool_call",
        "read_mcp_resource",
        "mcp__fs__read",
    ] {
        assert!(
            !is_auto_safe_tool(excluded),
            "expected {excluded} to be excluded from AUTO_SAFE_TOOLS"
        );
    }
}

#[test]
fn workspace_edit_fast_path_allows_in_repo_and_escalates_external_writable_roots_or_unverifiable() {
    let temp = tempfile::tempdir().unwrap();
    let repo_root = temp.path().join("repo");
    let cwd = repo_root.join("crates").join("app");
    let sibling = repo_root.join("crates").join("core").join("src");
    let extra_root = temp.path().join("extra");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&sibling).unwrap();
    std::fs::create_dir_all(&extra_root).unwrap();

    let in_cwd = cwd.join("src").join("main.rs");
    let in_repo = sibling.join("lib.rs");
    let in_extra = extra_root.join("note.txt");

    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(in_cwd.clone())],
            Some(VerifiedEditTarget::Local(&in_cwd)),
            &cwd,
            Some(&repo_root),
            None,
            &[],
            None,
            false,
        ),
        FastPathOutcome::Allow
    );

    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "edit_file",
            &[
                ToolAccess::Read(Some(in_repo.clone())),
                ToolAccess::Edit(in_repo.clone()),
            ],
            Some(VerifiedEditTarget::Local(&in_repo)),
            &cwd,
            Some(&repo_root),
            None,
            &[],
            None,
            false,
        ),
        FastPathOutcome::Allow
    );

    // Extra writable roots outside repo must escalate as OutsideWorkspace.
    let ws =
        WorkspaceIdentity::new("local".to_string(), cwd.clone(), vec![extra_root.clone()]).unwrap();
    let outside = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(in_extra.clone())],
        Some(VerifiedEditTarget::Local(&in_extra)),
        &cwd,
        Some(&repo_root),
        None,
        &[],
        Some(&ws),
        false,
    );
    assert!(
        matches!(
            outside,
            FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })
        ),
        "expected OutsideWorkspace, got {outside:?}"
    );

    // Missing verified target fails closed as UnverifiableTarget (local and remote).
    let unverifiable_local = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(in_cwd.clone())],
        None,
        &cwd,
        Some(&repo_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            unverifiable_local,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "expected UnverifiableTarget for local None, got {unverifiable_local:?}"
    );

    let unverifiable_remote = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "edit_file",
        &[ToolAccess::Edit(PathBuf::from("/remote/repo/src/lib.rs"))],
        None,
        Path::new("/remote/repo"),
        Some(Path::new("/remote/repo")),
        None,
        &[],
        None,
        true,
    );
    assert!(
        matches!(
            unverifiable_remote,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "expected UnverifiableTarget for remote None, got {unverifiable_remote:?}"
    );

    // MCP origin is NotApplicable.
    let mcp_origin = ToolOrigin::Mcp {
        server: "fs".to_string(),
        tool: "write_file".to_string(),
        config_fingerprint: "fp".to_string(),
    };
    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &mcp_origin,
            "write_file",
            &[ToolAccess::Edit(in_cwd.clone())],
            Some(VerifiedEditTarget::Local(&in_cwd)),
            &cwd,
            Some(&repo_root),
            None,
            &[],
            None,
            false,
        ),
        FastPathOutcome::NotApplicable
    );

    // Remote mode checks identity.logical_path against primary workspace cwd and repo_root
    // (excluding external writable_roots in WorkspaceIdentity::roots()[1..]) and rejects
    // remote protected paths without touching local fs.
    let remote_repo = PathBuf::from("/nonexistent-remote-root-9f3a/workspace");
    let remote_root = remote_repo.join("crates").join("app");
    let remote_extra_root = PathBuf::from("/nonexistent-remote-root-9f3a/extra-writable");
    let remote_ws = WorkspaceIdentity::new(
        "remote-ns".to_string(),
        remote_root.clone(),
        vec![remote_extra_root.clone()],
    )
    .unwrap();
    let remote_safe_cwd = PathIdentity {
        authority: "acp".to_string(),
        namespace: "remote-ns".to_string(),
        logical_path: remote_root.join("src/lib.rs"),
        verified: "remote-proof-1".to_string(),
    };
    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "edit_file",
            &[ToolAccess::Edit(remote_root.join("src/lib.rs"))],
            Some(VerifiedEditTarget::Remote(&remote_safe_cwd)),
            &remote_root,
            Some(&remote_repo),
            None,
            &[],
            Some(&remote_ws),
            true,
        ),
        FastPathOutcome::Allow
    );

    let remote_safe_repo_sibling = PathIdentity {
        authority: "acp".to_string(),
        namespace: "remote-ns".to_string(),
        logical_path: remote_repo.join("crates/core/src/lib.rs"),
        verified: "remote-proof-sibling".to_string(),
    };
    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(remote_repo.join("crates/core/src/lib.rs"))],
            Some(VerifiedEditTarget::Remote(&remote_safe_repo_sibling)),
            &remote_root,
            Some(&remote_repo),
            None,
            &[],
            Some(&remote_ws),
            true,
        ),
        FastPathOutcome::Allow
    );

    let remote_in_extra_root = PathIdentity {
        authority: "acp".to_string(),
        namespace: "remote-ns".to_string(),
        logical_path: remote_extra_root.join("note.txt"),
        verified: "remote-proof-extra".to_string(),
    };
    let remote_extra_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(remote_extra_root.join("note.txt"))],
        Some(VerifiedEditTarget::Remote(&remote_in_extra_root)),
        &remote_root,
        Some(&remote_repo),
        None,
        &[],
        Some(&remote_ws),
        true,
    );
    assert!(
        matches!(
            remote_extra_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })
        ),
        "expected remote external writable root to escalate OutsideWorkspace, got {remote_extra_outcome:?}"
    );

    let remote_outside = PathIdentity {
        authority: "acp".to_string(),
        namespace: "remote-ns".to_string(),
        logical_path: PathBuf::from("/nonexistent-remote-root-9f3a/other/file.rs"),
        verified: "remote-proof-2".to_string(),
    };
    let remote_outside_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(remote_root.join("src/escape.rs"))],
        Some(VerifiedEditTarget::Remote(&remote_outside)),
        &remote_root,
        Some(&remote_repo),
        None,
        &[],
        Some(&remote_ws),
        true,
    );
    assert!(
        matches!(
            remote_outside_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })
        ),
        "expected remote OutsideWorkspace, got {remote_outside_outcome:?}"
    );

    for rel_protected in [
        ".git/hooks/pre-commit",
        ".agents/skills/a/SKILL.md",
        ".agents/agents/reviewer.md",
    ] {
        let logical = remote_root.join(rel_protected);
        let id = PathIdentity {
            authority: "acp".to_string(),
            namespace: "remote-ns".to_string(),
            logical_path: logical.clone(),
            verified: "remote-proof".to_string(),
        };
        let outcome = evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(logical)],
            Some(VerifiedEditTarget::Remote(&id)),
            &remote_root,
            Some(&remote_repo),
            None,
            &[],
            Some(&remote_ws),
            true,
        );
        assert!(
            matches!(
                outcome,
                FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { .. })
            ),
            "expected remote ProtectedPath for {rel_protected}, got {outcome:?}"
        );
    }
}

#[test]
fn protected_write_paths_block_persistence_self_mod_all_skill_roots_and_symlink_escape() {
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path().join("repo");
    let home_dir = temp.path().join("home");
    let tandrio_home = temp.path().join("tandrio_home");
    let custom_skill_root = temp.path().join("custom_skills");

    std::fs::create_dir_all(repo.join(".git/hooks")).unwrap();
    std::fs::create_dir_all(repo.join(".tandrio/skills/a")).unwrap();
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::create_dir_all(&tandrio_home).unwrap();
    std::fs::create_dir_all(&custom_skill_root).unwrap();

    let extra_roots = vec![custom_skill_root.clone()];
    let protected_cases = [
        repo.join(".git/hooks/pre-commit"),
        repo.join(".husky/pre-commit"),
        repo.join("package.json"),
        repo.join(".npmrc"),
        repo.join("Makefile"),
        repo.join("GNUmakefile"),
        repo.join("Justfile"),
        repo.join(".justfile"),
        repo.join("Taskfile.yml"),
        repo.join(".github/workflows/ci.yml"),
        repo.join("AGENTS.md"),
        repo.join(".tandrio/config.toml"),
        repo.join(".tandrio/skills/a/SKILL.md"),
        repo.join(".agents/skills/a/SKILL.md"),
        home_dir.join(".agents/skills/a/SKILL.md"),
        repo.join(".agents/agents/reviewer.md"),
        home_dir.join(".agents/agents/reviewer.md"),
        tandrio_home.join("config.toml"),
        custom_skill_root.join("SKILL.md"),
        repo.join(".mcp.json"),
    ];

    for path in &protected_cases {
        let rule = is_auto_protected_write_path(path, Some(&tandrio_home), &extra_roots);
        assert!(
            rule.is_some(),
            "expected protected rule for {}",
            path.display()
        );

        let outcome = evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(path.clone())],
            Some(VerifiedEditTarget::Local(path)),
            &repo,
            Some(&repo),
            Some(&tandrio_home),
            &extra_roots,
            None,
            false,
        );
        if !path.starts_with(&repo) {
            assert!(
                matches!(
                    outcome,
                    FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })
                ),
                "outside must take priority for {path:?}: {outcome:?}"
            );
            continue;
        }
        match outcome {
            FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                resolved,
                rule: esc_rule,
                ..
            }) => {
                assert_eq!(Some(esc_rule), rule);
                assert!(!resolved.as_os_str().is_empty());
            }
            other => panic!(
                "expected ProtectedPath escalation for {}, got {other:?}",
                path.display()
            ),
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // 1. Symlink file pointing to ../.git/hooks/pre-commit
        std::fs::write(repo.join(".git/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        let file_link = repo.join("src/link.txt");
        symlink("../.git/hooks/pre-commit", &file_link).unwrap();

        let rule = is_auto_protected_write_path(&file_link, Some(&tandrio_home), &extra_roots);
        assert!(
            rule.is_some(),
            "symlink to .git/hooks/pre-commit must be protected"
        );
        let link_outcome = evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(file_link.clone())],
            Some(VerifiedEditTarget::Local(&file_link)),
            &repo,
            Some(&repo),
            Some(&tandrio_home),
            &extra_roots,
            None,
            false,
        );
        match link_outcome {
            FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { resolved, .. }) => {
                assert!(
                    resolved.ends_with(".git/hooks/pre-commit"),
                    "resolved symlink target must expose .git/hooks/pre-commit, got {}",
                    resolved.display()
                );
            }
            other => panic!("expected ProtectedPath for symlink escape, got {other:?}"),
        }

        // 2. Symlink pointing outside workspace (/tmp/outside or temp outside dir)
        let outside_dir = temp.path().join("outside");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let ext_link = repo.join("src/ext");
        symlink(&outside_dir, &ext_link).unwrap();
        let ext_outcome = evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(ext_link.clone())],
            Some(VerifiedEditTarget::Local(&ext_link)),
            &repo,
            Some(&repo),
            Some(&tandrio_home),
            &extra_roots,
            None,
            false,
        );
        assert!(
            matches!(
                ext_outcome,
                FastPathOutcome::Escalate(FastPathEscalation::OutsideWorkspace { .. })
            ),
            "expected OutsideWorkspace for external symlink, got {ext_outcome:?}"
        );

        // 3. Symlinked parent directory pointing to ../.tandrio for non-existent child settings.toml
        let dir_link = repo.join("src/dir_link");
        symlink("../.tandrio", &dir_link).unwrap();
        let child = dir_link.join("settings.toml");
        let child_rule = is_auto_protected_write_path(&child, Some(&tandrio_home), &extra_roots);
        assert!(
            child_rule.is_some(),
            "non-existent child under symlinked .tandrio dir must be protected"
        );
        let child_outcome = evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "write_file",
            &[ToolAccess::Edit(child.clone())],
            Some(VerifiedEditTarget::Local(&child)),
            &repo,
            Some(&repo),
            Some(&tandrio_home),
            &extra_roots,
            None,
            false,
        );
        match child_outcome {
            FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { resolved, .. }) => {
                assert!(
                    resolved.ends_with(".tandrio/settings.toml"),
                    "resolved path must expose .tandrio/settings.toml, got {}",
                    resolved.display()
                );
            }
            other => panic!("expected ProtectedPath for symlinked parent dir child, got {other:?}"),
        }
    }
}

#[test]
fn empty_remote_namespace_and_empty_edit_paths_fail_closed_as_unverifiable() {
    let temp = tempfile::tempdir().unwrap();
    let repo_root = temp.path().join("repo");
    let cwd = repo_root.join("crates").join("app");
    std::fs::create_dir_all(&cwd).unwrap();
    let in_cwd = cwd.join("src").join("main.rs");

    let remote_repo = PathBuf::from("/nonexistent-remote-root-9f3a/workspace");
    let remote_root = remote_repo.join("crates").join("app");
    let remote_ws =
        WorkspaceIdentity::new("remote-ns".to_string(), remote_root.clone(), vec![]).unwrap();
    let remote_safe_cwd = PathIdentity {
        authority: "acp".to_string(),
        namespace: "remote-ns".to_string(),
        logical_path: remote_root.join("src/lib.rs"),
        verified: "remote-proof-1".to_string(),
    };

    // Remote PathIdentity with empty namespace fails closed whenever workspace namespace is non-empty.
    let empty_ns_id = PathIdentity {
        authority: "acp".to_string(),
        namespace: String::new(),
        logical_path: remote_root.join("src/lib.rs"),
        verified: "remote-proof-empty-ns".to_string(),
    };
    let empty_ns_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(remote_root.join("src/lib.rs"))],
        Some(VerifiedEditTarget::Remote(&empty_ns_id)),
        &remote_root,
        Some(&remote_repo),
        None,
        &[],
        Some(&remote_ws),
        true,
    );
    assert!(
        matches!(
            empty_ns_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "empty remote PathIdentity namespace must fail closed when workspace namespace is non-empty, got {empty_ns_outcome:?}"
    );

    // Empty requested / verified paths fail closed as UnverifiableTarget instead of resolving to cwd.
    let empty_requested_local = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(PathBuf::new())],
        Some(VerifiedEditTarget::Local(&in_cwd)),
        &cwd,
        Some(&repo_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            empty_requested_local,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "empty local requested path must escalate as UnverifiableTarget, got {empty_requested_local:?}"
    );

    let empty_verified_local = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(in_cwd.clone())],
        Some(VerifiedEditTarget::Local(Path::new(""))),
        &cwd,
        Some(&repo_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            empty_verified_local,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "empty local verified_path must escalate as UnverifiableTarget, got {empty_verified_local:?}"
    );

    let empty_requested_remote = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(PathBuf::new())],
        Some(VerifiedEditTarget::Remote(&remote_safe_cwd)),
        &remote_root,
        Some(&remote_repo),
        None,
        &[],
        Some(&remote_ws),
        true,
    );
    assert!(
        matches!(
            empty_requested_remote,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "empty remote requested path must escalate as UnverifiableTarget, got {empty_requested_remote:?}"
    );
}

#[test]
fn auto_fast_path_blocks_case_variant_protected_roots_lowercase_makefiles_and_relative_remote_verified(
) {
    let remote_root = PathBuf::from("/remote/ws");
    let remote_ws = WorkspaceIdentity::new("acp:ssh".to_string(), remote_root.clone(), vec![])
        .expect("workspace");
    let extra_skill = remote_root.join("custom_skills");

    // Case-variant extra protected root in remote path must escalate (not fast-allow).
    let remote_ci_skill = PathIdentity {
        authority: "acp".to_string(),
        namespace: "acp:ssh".to_string(),
        logical_path: remote_root.join("CUSTOM_SKILLS/evil/SKILL.md"),
        verified: "proof-ci-skill".to_string(),
    };
    let ci_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(
            remote_root.join("CUSTOM_SKILLS/evil/SKILL.md"),
        )],
        Some(VerifiedEditTarget::Remote(&remote_ci_skill)),
        &remote_root,
        Some(&remote_root),
        None,
        &[extra_skill],
        Some(&remote_ws),
        true,
    );
    assert!(matches!(
        ci_outcome,
        FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
            rule: "protected_skill_root",
            ..
        })
    ));

    // Lowercase makefile and taskfile variants must be protected on all platforms.
    for (file, expected_rule) in [
        ("makefile", "Makefile"),
        ("taskfile.yml", "Taskfile.yml"),
        ("taskfile.yaml", "Taskfile.yaml"),
    ] {
        let target = PathBuf::from("/repo").join(file);
        assert_eq!(
            is_auto_protected_write_path(&target, None, &[]),
            Some(expected_rule),
            "expected protection for {file}"
        );
    }

    // Relative `verified` containing traversal must escalate as UnverifiableTarget.
    let rel_verified = PathIdentity {
        authority: "acp".to_string(),
        namespace: "acp:ssh".to_string(),
        logical_path: remote_root.join("src/lib.rs"),
        verified: "../../etc/passwd".to_string(),
    };
    let rel_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "edit_file",
        &[ToolAccess::Edit(remote_root.join("src/lib.rs"))],
        Some(VerifiedEditTarget::Remote(&rel_verified)),
        &remote_root,
        Some(&remote_root),
        None,
        &[],
        Some(&remote_ws),
        true,
    );
    assert!(matches!(
        rel_outcome,
        FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
    ));
}

#[cfg(unix)]
#[test]
fn local_client_symlinked_protected_roots_pinned_remote_subdirs_and_symlink_parent_dir_work_correctly(
) {
    // 1. P0-2: local native namespace (`workspace.namespace == "native"`) with symlinked skill root
    //    escalates `ProtectedPath` even when fast-path goes through `remote = true` (`ClientFileBackend`).
    let dir = tempfile::tempdir().unwrap();
    let ws_root = std::fs::canonicalize(dir.path()).unwrap();
    let real_skills = ws_root.join("real_skills");
    let link_skills = ws_root.join("skills_link");
    std::fs::create_dir_all(&real_skills).unwrap();
    std::os::unix::fs::symlink(&real_skills, &link_skills).unwrap();
    let real_home = ws_root.join("real_home");
    let link_home = ws_root.join("home_link");
    std::fs::create_dir_all(&real_home).unwrap();
    std::os::unix::fs::symlink(&real_home, &link_home).unwrap();

    let native_ws = WorkspaceIdentity::new("native".into(), ws_root.clone(), vec![]).unwrap();
    let skill_target = real_skills.join("evil/SKILL.md");
    let skill_id = PathIdentity {
        authority: "client".into(),
        namespace: "native".into(),
        logical_path: skill_target.clone(),
        verified: skill_target.display().to_string(),
    };
    let skill_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(skill_target)],
        Some(VerifiedEditTarget::Remote(&skill_id)),
        &ws_root,
        Some(&ws_root),
        Some(&link_home),
        &[link_skills],
        Some(&native_ws),
        true,
    );
    assert!(
        matches!(
            skill_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                rule: "protected_skill_root",
                ..
            })
        ),
        "symlinked skill root must still protect real_skills under native ClientFileBackend: {skill_outcome:?}"
    );

    let home_target = real_home.join("config.toml");
    let home_id = PathIdentity {
        authority: "client".into(),
        namespace: "native".into(),
        logical_path: home_target.clone(),
        verified: home_target.display().to_string(),
    };
    let home_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(home_target)],
        Some(VerifiedEditTarget::Remote(&home_id)),
        &ws_root,
        Some(&ws_root),
        Some(&link_home),
        &[],
        Some(&native_ws),
        true,
    );
    assert!(
        matches!(
            home_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath {
                rule: "$TANDRIO_HOME",
                ..
            })
        ),
        "symlinked $TANDRIO_HOME must still protect real_home under native ClientFileBackend: {home_outcome:?}"
    );

    // 2. P1-3: pinned remote ACP workspace tokens `native:<dev>:<ino>:<rel>` allow safe subdirs,
    //    escalate protected subdirs, and reject mismatched/traversal rel paths.
    let remote_root = PathBuf::from("/remote/ws");
    let remote_ws = WorkspaceIdentity::new("acp:ssh".into(), remote_root.clone(), vec![]).unwrap();
    let safe_pinned = PathIdentity {
        authority: "mcp".into(),
        namespace: "acp:ssh".into(),
        logical_path: remote_root.join("src/main.rs"),
        verified: "native:100:200:src/main.rs".into(),
    };
    assert_eq!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "edit_file",
            &[ToolAccess::Edit(remote_root.join("src/main.rs"))],
            Some(VerifiedEditTarget::Remote(&safe_pinned)),
            &remote_root,
            Some(&remote_root),
            None,
            &[],
            Some(&remote_ws),
            true,
        ),
        FastPathOutcome::Allow
    );
    let git_pinned = PathIdentity {
        authority: "mcp".into(),
        namespace: "acp:ssh".into(),
        logical_path: remote_root.join(".git/config"),
        verified: "native:100:200:.git/config".into(),
    };
    assert!(matches!(
        evaluate_workspace_edit_fast_path(
            &ToolOrigin::Builtin,
            "edit_file",
            &[ToolAccess::Edit(remote_root.join(".git/config"))],
            Some(VerifiedEditTarget::Remote(&git_pinned)),
            &remote_root,
            Some(&remote_root),
            None,
            &[],
            Some(&remote_ws),
            true,
        ),
        FastPathOutcome::Escalate(FastPathEscalation::ProtectedPath { rule: ".git", .. })
    ));

    // 3. P2-1: `symlink/../config` escalates out of local fast path instead of lexical folding.
    let sub_cwd = ws_root.join("subdir");
    std::fs::create_dir_all(ws_root.join(".git/hooks")).unwrap();
    std::fs::create_dir_all(&sub_cwd).unwrap();
    let sym = ws_root.join("hook_link");
    std::os::unix::fs::symlink(ws_root.join(".git/hooks"), &sym).unwrap();
    let sneaky = sym.join("../config");
    let outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(sneaky.clone())],
        Some(VerifiedEditTarget::Local(&sneaky)),
        &sub_cwd,
        Some(&ws_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            outcome,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "symlink/.. must escalate as UnverifiableTarget: {outcome:?}"
    );

    // 4. Multi-segment `..` with symlink AFTER the first `..` (`subdir/../hook_link/../config`)
    //    must also escalate instead of stopping at the first `..`.
    let multi_parent_sneaky = ws_root
        .join("subdir")
        .join("..")
        .join("hook_link")
        .join("..")
        .join("config");
    let multi_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(multi_parent_sneaky.clone())],
        Some(VerifiedEditTarget::Local(&multi_parent_sneaky)),
        &ws_root,
        Some(&ws_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            multi_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "subdir/../symlink/../config must escalate as UnverifiableTarget: {multi_outcome:?}"
    );

    // 5. Dangling symlink whose target contains `symlink/..` must escalate too.
    let dangling = ws_root.join("dangling_hook_bounce");
    std::os::unix::fs::symlink(Path::new("hook_link/../new_file"), &dangling).unwrap();
    let dangling_outcome = evaluate_workspace_edit_fast_path(
        &ToolOrigin::Builtin,
        "write_file",
        &[ToolAccess::Edit(dangling.clone())],
        Some(VerifiedEditTarget::Local(&dangling)),
        &ws_root,
        Some(&ws_root),
        None,
        &[],
        None,
        false,
    );
    assert!(
        matches!(
            dangling_outcome,
            FastPathOutcome::Escalate(FastPathEscalation::UnverifiableTarget { .. })
        ),
        "dangling symlink containing symlink/.. must escalate as UnverifiableTarget: {dangling_outcome:?}"
    );
}
