use std::path::Path;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tools::*;

fn analyze(cmd: &str, cwd: &Path) -> ShellAnalysis {
    analyze_shell_command(
        cmd,
        &ShellAnalysisContext {
            cwd,
            exports: &[],
            shell: &BackendShell::Bash {
                program: "bash".into(),
            },
            environment: &ShellEnvironmentEvidence::for_analysis_test(
                ReadonlyEnvPolicy::CleanIsolated,
                None,
            ),
        },
    )
}

fn rule(tool: RuleTool, action: RuleAction, pattern: &str) -> PermissionRule {
    PermissionRule {
        tool,
        action,
        pattern: Some(pattern.into()),
    }
}

fn session(rules: &[PermissionRule]) -> SessionPolicy {
    SessionPolicy {
        policy: PermissionPolicy::compile(rules).unwrap(),
        enforce_workspace_boundary: true,
        ..Default::default()
    }
}

fn inspect(cwd: &Path, cmd: &str, policy: &SessionPolicy) -> ShellPolicyEvaluation {
    let analysis = analyze(cmd, cwd);
    let ctx = ToolContext::new(cwd.into(), CancellationToken::new());
    ctx.resolve_shell_accesses(&analysis, policy, None, true)
        .evaluate(cmd, &analysis, policy, cwd)
}

#[test]
fn shell_deny_and_ask_match_the_real_call_and_target() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let mut rules = default_sensitive_rules();
    rules.push(rule(RuleTool::Bash, RuleAction::Allow, "*"));
    for cmd in [
        "cat .env",
        "echo > .env",
        "tee .env",
        "sed -i 's/a/b/' .env",
        "cp public .env",
    ] {
        assert!(
            matches!(
                inspect(&cwd, cmd, &session(&rules)).evaluation.verdict,
                Some(PolicyVerdict::Deny(_))
            ),
            "{cmd}"
        );
    }
    let read_allow = rule(RuleTool::Read, RuleAction::Allow, "**");
    assert_eq!(
        inspect(
            &cwd,
            "cat file",
            &session(std::slice::from_ref(&read_allow))
        )
        .evaluation
        .verdict,
        None
    );
    assert!(matches!(
        inspect(
            &cwd,
            "cat file",
            &session(&[read_allow, rule(RuleTool::Bash, RuleAction::Ask, "cat *")])
        )
        .evaluation
        .verdict,
        Some(PolicyVerdict::Ask(_))
    ));
    let ev = inspect(
        &cwd,
        "tee one two",
        &session(&[PermissionRule {
            tool: RuleTool::Edit,
            action: RuleAction::Ask,
            pattern: None,
        }]),
    )
    .evaluation;
    assert_eq!(ev.ask_matches.len(), 2);
    for leaf in ["one", "two"] {
        assert!(ev
            .ask_matches
            .iter()
            .any(|m| m.scope == ApprovalScope::Exact(cwd.join(leaf))));
    }
}

#[cfg(unix)]
#[test]
fn local_aliases_dangling_target_and_physical_parent_are_checked() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir_all(cwd.join("protected/sub")).unwrap();
    symlink("protected/sub", cwd.join("dir")).unwrap();
    symlink("protected/missing", cwd.join("alias")).unwrap();
    let p = session(&[
        rule(RuleTool::Edit, RuleAction::Deny, "protected/missing"),
        rule(RuleTool::Read, RuleAction::Deny, "protected/input"),
    ]);
    for cmd in ["echo > alias", "cat dir/../input"] {
        assert!(
            matches!(
                inspect(&cwd, cmd, &p).evaluation.verdict,
                Some(PolicyVerdict::Deny(_))
            ),
            "{cmd}"
        );
    }
}

#[test]
fn deferred_destinations_preserve_mode_and_source_extent() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("out")).unwrap();
    std::fs::write(cwd.join("a"), "a").unwrap();
    std::fs::write(cwd.join("b"), "b").unwrap();
    let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, "out/b")]);
    for cmd in ["cp a b out", "mv a b out", "install -t out a b"] {
        assert!(
            matches!(
                inspect(&cwd, cmd, &p).evaluation.verdict,
                Some(PolicyVerdict::Deny(_))
            ),
            "{cmd}"
        );
    }
    for cmd in ["cp a b", "cp a missing", "install -T a b"] {
        assert!(inspect(&cwd, cmd, &p).unverifiable.is_empty(), "{cmd}");
    }
    for cmd in ["cp a b missing", "install -t b a", "rm -rf out; cp b out"] {
        assert!(!inspect(&cwd, cmd, &p).unverifiable.is_empty(), "{cmd}");
    }
}

#[test]
fn tree_intersection_is_bounded_and_distinguishes_unknown() {
    let cwd = Path::new("/work");
    for pattern in ["source/private/key", "**/.env", "source/**/secrets"] {
        let ev = session(&[rule(RuleTool::Read, RuleAction::Deny, pattern)])
            .policy
            .evaluate_shell_tree(&cwd.join("source"), ShellAccessKind::Read, cwd);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{pattern}"
        );
    }
    let test = |pattern| {
        session(&[rule(RuleTool::Read, RuleAction::Deny, pattern)])
            .policy
            .evaluate_shell_tree(&cwd.join("source"), ShellAccessKind::Read, cwd)
    };
    assert!(test("other/**").unverifiable.is_empty());
    assert!(!test("[st]*/[ab]*").unverifiable.is_empty());
}

#[cfg(unix)]
#[test]
fn logical_authorities_do_not_inspect_host_aliases() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    symlink(".env", cwd.join("alias")).unwrap();
    let ws = WorkspaceIdentity::new("remote".into(), cwd.clone(), vec![]).unwrap();
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new()).with_workspace(ws);
    let p = session(&default_sensitive_rules());
    for cmd in [
        "cat alias",
        "tee alias",
        "cp input alias",
        "mv input alias",
        "install input alias",
        "cat .env",
    ] {
        let a = analyze(cmd, &cwd);
        let r = ctx.resolve_shell_accesses(&a, &p, None, true);
        assert!(r.resolved.iter().all(|r| r.local_evidence.is_none()));
        let ev = r.evaluate(cmd, &a, &p, &cwd);
        assert!(
            ev.unverifiable
                .contains(&ShellAnalysisIssue::TargetProofUnavailable),
            "{cmd}"
        );
        assert_eq!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            cmd == "cat .env",
            "{cmd}"
        );
    }
}

#[test]
fn native_handle_must_match_and_share_the_candidate_budget() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let ws = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![]).unwrap();
    let p = session(&[]);
    let make = || {
        Arc::new(NativeFileBackend::new(
            ws.clone(),
            p.clone(),
            FileOpLock::new(),
        ))
    };
    let native = make();
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_workspace(ws.clone())
        .with_files(native.clone());
    let mut a = analyze("cat file", &cwd);
    for proof in [None, Some(&make())] {
        assert!(!ctx
            .resolve_shell_accesses(&a, &p, proof, true)
            .evaluate("cat file", &a, &p, &cwd)
            .unverifiable
            .is_empty());
    }
    assert!(ctx
        .resolve_shell_accesses(&a, &p, Some(&native), true)
        .evaluate("cat file", &a, &p, &cwd)
        .unverifiable
        .is_empty());
    a.candidate_count = 256;
    let ev = ctx
        .resolve_shell_accesses(&a, &p, Some(&native), true)
        .evaluate("cat file", &a, &p, &cwd);
    assert!(ev.unverifiable.contains(&ShellAnalysisIssue::AnalysisLimit));
}

#[cfg(unix)]
#[test]
fn conditional_edits_and_aliased_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("already")).unwrap();
    std::os::unix::fs::symlink("already", cwd.join("alias")).unwrap();
    let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, "already")]);
    let cmd = format!("mkdir -p {}/already/new", cwd.display());
    let ev = inspect(&cwd, &cmd, &p);
    assert!(
        !ev.outside_write_boundary && ev.evaluation.verdict.is_none(),
        "{ev:?}"
    );
    let ev = inspect(&cwd, "touch already/new; cat alias/new", &p);
    assert!(
        ev.unverifiable
            .contains(&ShellAnalysisIssue::IdentityMutation),
        "{ev:?}"
    );
    let outside = tempfile::tempdir().unwrap();
    let ev = inspect(&cwd, &format!("tee {}/new", outside.path().display()), &p);
    assert!(ev.outside_write_boundary);
}

#[cfg(unix)]
#[test]
fn alias_proofs_follow_execution_order_and_concurrent_mutations() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("real")).unwrap();
    std::os::unix::fs::symlink("real", cwd.join("alias")).unwrap();
    let p = session(&[rule(RuleTool::Read, RuleAction::Deny, "real/secret")]);
    let earlier = inspect(&cwd, "cat alias/secret; rm real/secret", &p);
    assert!(
        matches!(earlier.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
        "{earlier:?}"
    );
    for command in [
        "rm real/secret; cat alias/secret",
        "cat alias/secret | rm real/secret",
    ] {
        let ev = inspect(&cwd, command, &p);
        assert!(
            ev.unverifiable
                .contains(&ShellAnalysisIssue::IdentityMutation),
            "{ev:?}"
        );
        assert!(
            !matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{ev:?}"
        );
    }
}

#[test]
fn recursive_transfer_checks_destination_tree_even_before_it_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, "out/secret")]);
    let result = inspect(&cwd, "cp -r src out", &p);
    assert!(
        matches!(result.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
        "{result:?}"
    );
    std::fs::create_dir_all(cwd.join("out/src")).unwrap();
    assert!(!inspect(&cwd, "cp -r src out", &p).unverifiable.is_empty());
    let p = session(&[rule(RuleTool::Read, RuleAction::Deny, "**/*.pem")]);
    assert!(matches!(
        inspect(&cwd, "grep -r pattern src", &p).evaluation.verdict,
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn definite_boundary_violation_survives_an_unrelated_earlier_edit() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let p = session(&[]);
    let new = outside.path().canonicalize().unwrap().join("missing");
    for cmd in [
        format!("mkdir -p {}", new.display()),
        format!("touch file; tee {}", new.display()),
    ] {
        assert!(inspect(&cwd, &cmd, &p).outside_write_boundary, "{cmd}");
    }
}

#[test]
fn review_roots_independently_enforce_write_boundary() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let cwd = base.join("cwd");
    let extra = base.join("readonly");
    let writable = base.join("writable");
    let missing = base.join("missing");
    for dir in [&cwd, &extra, &writable] {
        std::fs::create_dir(dir).unwrap();
    }
    let mut p = session(&[]);
    p.writable_roots = vec![writable.clone(), missing.clone()];
    let ws = WorkspaceIdentity::new("native".into(), cwd.clone(), vec![extra.clone()]).unwrap();
    let native = Arc::new(NativeFileBackend::new(
        ws.clone(),
        p.clone(),
        FileOpLock::new(),
    ));
    let ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_workspace(ws)
        .with_files(native.clone());
    for (dir, outside) in [
        (&extra, true),
        (&cwd, false),
        (&writable, false),
        (&missing, false),
    ] {
        let cmd = format!("tee {}/file", dir.display());
        let a = analyze(&cmd, &cwd);
        let ev = ctx
            .resolve_shell_accesses(&a, &p, Some(&native), true)
            .evaluate(&cmd, &a, &p, &cwd);
        assert_eq!(ev.outside_write_boundary, outside, "{cmd}: {ev:?}");
    }
}

#[cfg(unix)]
#[test]
fn review_recursive_link_following_requires_more_than_a_root_prefix() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("tree")).unwrap();
    std::fs::write(cwd.join("secret"), "x").unwrap();
    std::os::unix::fs::symlink("../secret", cwd.join("tree/link")).unwrap();
    let p = session(&[
        rule(RuleTool::Read, RuleAction::Deny, "secret"),
        rule(RuleTool::Bash, RuleAction::Allow, "*"),
    ]);
    for cmd in [
        "grep -R x tree",
        "grep --dereference-recursive x tree",
        "grep -inR x tree",
        "rg --follow x tree",
        "cp -RL tree out",
        "cp -r tree out",
    ] {
        let ev = inspect(&cwd, cmd, &p);
        assert!(!ev.unverifiable.is_empty(), "{cmd}: {ev:?}");
    }
    assert!(inspect(&cwd, "grep -r x tree", &p).unverifiable.is_empty());
    assert!(matches!(
        inspect(&cwd, "grep -R x tree secret", &p)
            .evaluation
            .verdict,
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn review_copy_directory_contents_does_not_append_source_basename() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    std::fs::create_dir(cwd.join("dest")).unwrap();
    let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, "dest/private")]);
    for src in ["src/./", "src/.", "src/.///", ".", "./"] {
        let cmd = format!("cp -r {src} dest");
        let a = analyze(&cmd, &cwd);
        let r = ToolContext::new(cwd.clone(), CancellationToken::new())
            .resolve_shell_accesses(&a, &p, None, true);
        assert!(
            !r.resolved
                .iter()
                .any(|r| r.access.kind == ShellAccessKind::Edit
                    && r.access.path.starts_with(cwd.join("dest"))
                    && r.access.path != cwd.join("dest")),
            "{cmd}"
        );
        let ev = r.evaluate(&cmd, &a, &p, &cwd);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_)))
                || !ev.unverifiable.is_empty(),
            "{cmd}: {ev:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn review_distinct_unlink_and_move_entries_have_distinct_edit_asks() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("real")).unwrap();
    std::fs::write(cwd.join("target"), "x").unwrap();
    std::os::unix::fs::symlink("real", cwd.join("dir")).unwrap();
    for leaf in ["a", "b"] {
        std::os::unix::fs::symlink("../target", cwd.join("real").join(leaf)).unwrap();
    }
    let p = session(&[rule(RuleTool::Edit, RuleAction::Ask, "**")]);
    for (cmd, leaves) in [
        ("rm dir/a dir/b", vec!["a", "b"]),
        ("mv dir/a dir/b", vec!["a"]),
    ] {
        let ev = inspect(&cwd, cmd, &p);
        for leaf in leaves {
            assert!(
                ev.evaluation
                    .ask_matches
                    .iter()
                    .any(|m| m.scope == ApprovalScope::Exact(cwd.join("real").join(leaf))),
                "{cmd}: {ev:?}"
            );
        }
    }
    let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, "target")]);
    assert!(matches!(
        inspect(&cwd, "rm dir/a", &p).evaluation.verdict,
        Some(PolicyVerdict::Deny(_))
    ));
}

#[test]
fn review_both_policy_entries_identify_existing_tree_merge() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    std::fs::create_dir_all(cwd.join("dest/src")).unwrap();
    let p = session(&[]);
    let cmd = "cp -R src dest";
    let a = analyze(cmd, &cwd);
    let r = ToolContext::new(cwd.clone(), CancellationToken::new())
        .resolve_shell_accesses(&a, &p, None, true);
    for ev in [
        p.policy.evaluate_shell_accesses(cmd, &a, &r.resolved, &cwd),
        r.evaluate(cmd, &a, &p, &cwd),
    ] {
        assert!(
            ev.unverifiable
                .contains(&ShellAnalysisIssue::TargetProofUnavailable),
            "{ev:?}"
        );
    }
}

#[test]
fn review_recursive_copy_slash_retains_both_tree_destinations() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    std::fs::create_dir(cwd.join("src")).unwrap();
    std::fs::create_dir(cwd.join("dest")).unwrap();
    for (command, blocked) in [
        ("cp -R src/ dest", "dest/private"),
        ("cp -R src/ dest", "dest/src/private"),
        ("cp -R src/./ dest", "dest/private"),
    ] {
        let p = session(&[rule(RuleTool::Edit, RuleAction::Deny, blocked)]);
        let ev = inspect(&cwd, command, &p);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{command} {blocked}: {ev:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn inspection_checks_real_targets_and_repository_wide_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().canonicalize().unwrap();
    let root = parent.join("project");
    let sub = root.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("public.rs"), "test").unwrap();
    std::fs::write(root.join("private.txt"), "test").unwrap();
    let git = |argv: &[&str]| {
        assert!(std::process::Command::new("git")
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null"
            ])
            .args(argv)
            .status()
            .unwrap()
            .success())
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "test"]);
    git(&["tag", "release.1"]);
    let check = |cwd: &Path, cmd: &str, p: &SessionPolicy| {
        let analysis = analyze(cmd, cwd);
        let ctx = ToolContext::new(root.clone(), CancellationToken::new());
        let mut resolution = ctx.resolve_shell_accesses(&analysis, p, None, true);
        resolution.inspect_queries(&analysis, cwd, &root, &[], &ctx.cancel);
        resolution.evaluate(cmd, &analysis, p, &root)
    };
    let defaults = session(&default_sensitive_rules());
    for cmd in [
        "git diff --stat",
        "git status --short",
        "git log --oneline -5",
        "git show HEAD",
        "rg -n example .",
        "rg -n example . | cut -d: -f1 | sort -u",
        "cd src && git diff public.rs",
        "git diff | head -n 20",
    ] {
        let result = check(&root, cmd, &defaults);
        assert!(
            result.unverifiable.is_empty()
                && !matches!(result.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{cmd}: {result:?}"
        );
    }
    let deny = session(&[rule(RuleTool::Read, RuleAction::Deny, "private.txt")]);
    assert!(matches!(
        check(&root, "git blame -L 1,1 private.txt", &deny)
            .evaluation
            .verdict,
        Some(PolicyVerdict::Deny(_))
    ));
    // Make the protected sibling a real change, including when invoked from src/.
    std::fs::write(root.join("private.txt"), "private change").unwrap();
    for cmd in [
        "git diff --name-only",
        "git show --name-only refs/heads/main",
        "git show release.1",
        "git log --check -1",
    ] {
        let result = check(&sub, cmd, &deny);
        assert!(
            matches!(result.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{cmd}: {result:?}"
        );
    }
    assert!(check(&root, "cd .. && pwd", &defaults)
        .unverifiable
        .contains(&ShellAnalysisIssue::OutsideDirectory));
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    std::os::unix::fs::symlink("a/b", root.join("link")).unwrap();
    assert!(check(&root, "cd link/../.. && pwd", &defaults)
        .unverifiable
        .contains(&ShellAnalysisIssue::OutsideDirectory));
    assert!(matches!(
        check(&root, "cd src && git diff", &deny).evaluation.verdict,
        Some(PolicyVerdict::Deny(_))
    ));
    std::fs::write(root.join(".gitignore"), "private.txt\n").unwrap();
    std::fs::write(root.join(".rgignore"), "!private.txt\n").unwrap();
    assert!(matches!(
        check(&root, "rg -n test .", &deny).evaluation.verdict,
        Some(PolicyVerdict::Deny(_))
    ));
    for command in [
        "rg --hidden test .",
        "rg test . | cut -d: -f1 | sort -u",
        "nl -ba private.txt",
        "cut -d: -f1 private.txt",
        "file private.txt",
    ] {
        assert!(
            matches!(
                check(&root, command, &deny).evaluation.verdict,
                Some(PolicyVerdict::Deny(_))
            ),
            "{command}"
        );
    }
    std::fs::write(root.join("test.key"), "test").unwrap();
    assert!(matches!(
        check(&root, "rg -n test .", &defaults).evaluation.verdict,
        Some(PolicyVerdict::Deny(_))
    ));
}

#[cfg(unix)]
#[test]
fn diff_approval_checks_only_the_requested_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("git")
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.hooksPath=/dev/null"
            ])
            .args(args)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    let public = root.join("readme.md");
    let protected = root.join(".env.example");
    std::fs::write(&public, "original\n").unwrap();
    std::fs::write(&protected, "fixture\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "initial"]);
    let defaults = session(&default_sensitive_rules());
    let ctx = ToolContext::new(root.clone(), CancellationToken::new());
    let check = |command: &str, denied: bool| {
        let analysis = analyze(command, &root);
        assert!(analysis.git_inspection, "{command}");
        let mut resolution = ctx.resolve_shell_accesses(&analysis, &defaults, None, true);
        resolution.inspect_queries(&analysis, &root, &root, &[], &ctx.cancel);
        let result = resolution.evaluate(command, &analysis, &defaults, &root);
        assert!(result.unverifiable.is_empty(), "{command}: {result:?}");
        assert_eq!(
            matches!(result.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            denied,
            "{command}: {result:?}"
        );
    };
    std::fs::write(&public, "only public changes\n").unwrap();
    check("git diff --stat", false);
    check("git diff HEAD", false);
    check("git diff -- .env.example", true);
    check("git ls-files", true);
    git(&["add", "readme.md"]);
    check("git diff --cached --stat", false);
    git(&["commit", "-qm", "public"]);
    check("git diff HEAD~1 HEAD", false);
    check("git diff HEAD~1..HEAD", false);
    std::fs::write(&protected, "changed fixture\n").unwrap();
    std::fs::write(&public, "another public change\n").unwrap();
    check("git diff --stat", true);
    check("git diff --stat -- readme.md", false);
    check("git diff --cached", false);
    git(&["add", ".env.example"]);
    check("git diff --staged", true);
    check("git diff", false);
    check("git diff HEAD", true);
    git(&["commit", "-qm", "protected"]);
    check("git diff HEAD~1 HEAD", true);
    check("git diff HEAD~1..HEAD", true);
    git(&["mv", ".env.example", "renamed.txt"]);
    check("git diff --cached --name-only", true);

    // The approval probe itself must not run configured helpers or update
    // the user's index, even when the worktree contains filtered paths.
    std::fs::write(root.join(".gitattributes"), "readme.md filter=fixture\n").unwrap();
    git(&["config", "filter.fixture.clean", "touch filter-ran && cat"]);
    git(&["config", "filter.fixture.required", "true"]);
    git(&["config", "diff.external", "touch diff-ran"]);
    let before = std::fs::read(root.join(".git/index")).unwrap();
    check("git diff --stat", false);
    assert!(!root.join("filter-ran").exists());
    assert!(!root.join("diff-ran").exists());
    assert_eq!(before, std::fs::read(root.join(".git/index")).unwrap());
}

#[cfg(unix)]
fn auto_inspect(cwd: &Path, command: &str, policy: &SessionPolicy) -> ShellPolicyEvaluation {
    let backend = NativeCommandBackend::new();
    let state = ShellStateSnapshot {
        cwd: cwd.to_owned(),
        exports: String::new(),
    };
    let analysis = ShellAnalysis::for_auto(
        command,
        &ShellAnalysisContext {
            cwd,
            exports: &[],
            shell: &backend.shell_capability(),
            environment: &ShellEnvironmentEvidence::capture(&backend, &state, true),
        },
    );
    let ctx = ToolContext::new(cwd.to_owned(), CancellationToken::new());
    let mut resolution = ctx.resolve_shell_accesses(&analysis, policy, None, true);
    resolution.inspect_queries(&analysis, cwd, cwd, &[], &ctx.cancel);
    resolution.evaluate(command, &analysis, policy, cwd)
}

#[cfg(unix)]
#[test]
fn auto_candidate_paths_check_both_read_and_edit_rules() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), "fn main() {}").unwrap();
    std::os::unix::fs::symlink("src/lib.rs", root.join("alias.rs")).unwrap();
    let deny = session(&[rule(RuleTool::Edit, RuleAction::Deny, "src/lib.rs")]);
    for cmd in [
        "rustfmt src/lib.rs",
        "gzip alias.rs",
        "custom-tool --target=alias.rs",
        "custom-tool src/lib.rs",
        "custom-tool -- src/lib.rs",
    ] {
        let ev = auto_inspect(&root, cmd, &deny);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{cmd}: {ev:?}"
        );
    }
    for cmd in [
        "rustfmt --check src/lib.rs",
        "cat alias.rs",
        "custom-tool other.rs",
        "custom-tool other.rs | head",
        "custom-tool other.rs | cat alias.rs",
    ] {
        let ev = auto_inspect(&root, cmd, &deny);
        assert!(
            ev.evaluation.verdict.is_none() && ev.unverifiable.is_empty(),
            "{cmd}: {ev:?}"
        );
    }
    for cmd in [
        "custom-tool other.rs | cat other.rs",
        "custom-tool other.rs && cat other.rs",
    ] {
        let ev = auto_inspect(&root, cmd, &deny);
        assert!(
            ev.unverifiable
                .contains(&ShellAnalysisIssue::IdentityMutation),
            "{cmd}: {ev:?}"
        );
    }
    let ask = session(&[rule(RuleTool::Edit, RuleAction::Ask, "src/lib.rs")]);
    let ev = auto_inspect(&root, "custom-tool --target=alias.rs", &ask);
    assert!(
        matches!(ev.evaluation.verdict, Some(PolicyVerdict::Ask(_)))
            && !ev.evaluation.ask_matches.is_empty(),
        "{ev:?}"
    );
    let read = session(&[rule(RuleTool::Read, RuleAction::Deny, "src/lib.rs")]);
    assert!(matches!(
        auto_inspect(&root, "custom-tool alias.rs", &read)
            .evaluation
            .verdict,
        Some(PolicyVerdict::Deny(_))
    ));
}

#[cfg(unix)]
#[test]
fn auto_search_respects_ignore_overrides_in_commands_and_pipelines() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/private.txt"), "fixture").unwrap();
    std::fs::write(root.join("src/.rgignore"), "private.txt\n").unwrap();
    let deny = session(&[rule(RuleTool::Read, RuleAction::Deny, "src/private.txt")]);
    for flags in [
        "--no-ignore",
        "-u",
        "-uu",
        "-uuu",
        "--unrestricted",
        "--glob '*.txt'",
    ] {
        for pipe in ["", " | head -4"] {
            let cmd = format!("rg {flags} fixture src{pipe}");
            let ev = auto_inspect(&root, &cmd, &deny);
            assert!(
                matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
                "{cmd}: {ev:?}"
            );
        }
    }
    for flags in ["", "--hidden", "--ignore-case", "--smart-case"] {
        let ev = auto_inspect(&root, &format!("rg {flags} fixture src"), &deny);
        assert!(
            ev.evaluation.verdict.is_none() && ev.unverifiable.is_empty(),
            "{flags}: {ev:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn auto_search_case_flags_leave_hidden_files_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/private.rs"), "fixture").unwrap();
    let private = session(&[rule(RuleTool::Read, RuleAction::Deny, "src/private.rs")]);
    for cmd in ["rg --type rust fixture", "rg -t rust -i fixture | head"] {
        let ev = auto_inspect(&root, cmd, &private);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{cmd}: {ev:?}"
        );
    }
    std::fs::write(root.join("src/.hidden.txt"), "fixture").unwrap();
    let deny = session(&[rule(RuleTool::Read, RuleAction::Deny, "src/.hidden.txt")]);
    for flags in [
        "-i",
        "-S",
        "--ignore-case",
        "--smart-case",
        "--case-sensitive",
        "--no-ignore",
        "-u",
        "--fixed-strings",
    ] {
        let cmd = format!("rg {flags} fixture src | head -4");
        let ev = auto_inspect(&root, &cmd, &deny);
        assert!(
            ev.evaluation.verdict.is_none() && ev.unverifiable.is_empty(),
            "{cmd}: {ev:?}"
        );
    }
    for flags in ["--hidden", "-uu", "-uuu", "-u -u", "--hidden --ignore-case"] {
        let ev = auto_inspect(&root, &format!("rg {flags} fixture src"), &deny);
        assert!(
            matches!(ev.evaluation.verdict, Some(PolicyVerdict::Deny(_))),
            "{flags}: {ev:?}"
        );
    }
}
