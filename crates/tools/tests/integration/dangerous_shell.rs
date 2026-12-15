use std::path::Path;

use tools::{
    analyze_shell_command, BackendShell,
    DangerousShellKind::{
        self, GitDiscard, GitForcePush, GitRemoteDelete, GitRewrite, InfrastructureDestroy,
    },
    ReadonlyEnvPolicy,
    ShellAccessKind::{Edit, Read},
    ShellAnalysis, ShellAnalysisContext, ShellAnalysisIssue, ShellCommandSafety,
    ShellEnvironmentEvidence,
};

fn analyze(command: &str) -> ShellAnalysis {
    analyze_shell_command(
        command,
        &ShellAnalysisContext {
            cwd: Path::new("/repo"),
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

fn assert_danger(command: &str, kind: DangerousShellKind) {
    let analysis = analyze(command);
    assert_eq!(analysis.dangerous.len(), 1, "{command}: {analysis:?}");
    let evidence = &analysis.dangerous[0];
    assert_eq!(evidence.kind, kind, "{command}");
    assert!(
        command
            .get(evidence.source.clone())
            .is_some_and(|span| !span.is_empty()),
        "{command}: {evidence:?}"
    );
}

#[test]
fn git_discards_and_amend_use_decoded_executable_and_options() {
    for (git_args, kind) in [
        ("reset --ha'rd'", GitDiscard),
        ("clean --force", GitDiscard),
        ("clean -ffdx", GitDiscard),
        ("checkout -- path", GitDiscard),
        ("checkout HEAD -- path", GitDiscard),
        ("checkout -f other", GitDiscard),
        ("checkout --force other", GitDiscard),
        ("checkout -fb fresh", GitDiscard),
        ("checkout -b fresh -f", GitDiscard),
        ("switch -f other", GitDiscard),
        ("switch --force other", GitDiscard),
        ("switch --discard-changes other", GitDiscard),
        ("restore file", GitDiscard),
        ("restore --staged --worktree file", GitDiscard),
        ("stash drop stash@{0}", GitDiscard),
        ("stash clear", GitDiscard),
        ("commit -qm message --amend", GitRewrite),
    ] {
        assert_danger(&format!("git {git_args}"), kind);
        assert_danger(&format!("command env nice -n 2 timeout 3 /usr/bin/g\"i\"t -C sub -c color.ui=never {git_args}"), kind);
    }
    let command = "echo heading; sh -c 'git switch --discard-changes other'";
    assert_danger(command, GitDiscard);
    assert_eq!(
        &command[analyze(command).dangerous[0].source.clone()],
        "'git switch --discard-changes other'"
    );
}

#[test]
fn git_push_preserves_force_and_remote_delete_variants() {
    for (args, kind) in [
        ("--force origin main", GitForcePush),
        ("-fu origin main", GitForcePush),
        ("--force-with-lease origin main", GitForcePush),
        (
            "--force-with-lease=refs/heads/main:deadbeef origin main",
            GitForcePush,
        ),
        ("--force-if-includes origin main", GitForcePush),
        ("origin main +topic:topic", GitForcePush),
        ("-- origin main '+topic:topic'", GitForcePush),
        ("--mirror origin", GitForcePush),
        ("--delete origin topic", GitRemoteDelete),
        ("-d origin v1", GitRemoteDelete),
        ("origin :refs/heads/topic", GitRemoteDelete),
        ("origin :refs/tags/v1", GitRemoteDelete),
        ("origin +:refs/tags/v1", GitRemoteDelete),
        ("--repo=original origin +main:main", GitForcePush),
        ("--repo original origin :refs/heads/topic", GitRemoteDelete),
    ] {
        assert_danger(&format!("git push {args}"), kind);
        assert_danger(
            &format!("command /usr/bin/gi't' --no-optional-locks pu'sh' {args}"),
            kind,
        );
    }
}

#[test]
fn git_negation_uses_the_effective_option_value() {
    for (command, kind) in [
        ("git clean -fn --no-dry-run", GitDiscard),
        ("git switch --no-discard-changes -f other", GitDiscard),
        (
            "git push --dry-run --no-dry-run -f origin main",
            GitForcePush,
        ),
        (
            "git push --no-force-with-lease --force-with-lease origin main",
            GitForcePush,
        ),
        ("git commit --amend --dry-run --no-dry-run", GitRewrite),
    ] {
        assert_danger(command, kind);
        assert!(analyze(command).issues.is_empty(), "{command}");
    }
    for command in [
        "git checkout -f --no-force other",
        "git switch --discard-changes --no-discard-changes other",
        "git push -f --no-force origin main",
        "git push --force-with-lease --no-force-with-lease origin main",
        "git push --delete --no-delete origin main",
        "git commit --amend --no-amend",
    ] {
        let analysis = analyze(command);
        assert!(
            analysis.dangerous.is_empty() && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
}

#[test]
fn git_commit_short_n_disables_hooks_and_does_not_imply_dry_run() {
    for command in [
        "git commit -n --amend",
        "git commit --amend -n",
        "git commit -nqm message --amend",
    ] {
        assert_danger(command, GitRewrite);
        let analysis = analyze(command);
        assert!(analysis.issues.is_empty(), "{command}: {analysis:?}");
        assert_eq!(analysis.safety, ShellCommandSafety::Write, "{command}");
    }
    let analysis = analyze("git commit --amend -n --dry-run");
    assert!(
        analysis.dangerous.is_empty() && analysis.issues.is_empty(),
        "{analysis:?}"
    );
}

#[test]
fn explicit_helper_configuration_leaves_the_invocation_incomplete() {
    let command = "git -c core.fsmonitor=custom status";
    assert!(analyze(command)
        .issues
        .contains(&ShellAnalysisIssue::UnsupportedOptions));
    let command = "git -c core.sshCommand=custom push --force origin main";
    assert_danger(command, GitForcePush);
    assert!(analyze(command)
        .issues
        .contains(&ShellAnalysisIssue::UnsupportedOptions));
    let command = "cdk --app custom destroy Stack";
    assert_danger(command, InfrastructureDestroy);
    assert!(analyze(command)
        .issues
        .contains(&ShellAnalysisIssue::UnsupportedOptions));
    assert!(analyze("git -c color.ui=never checkout other")
        .issues
        .is_empty());
}

#[test]
fn infrastructure_destruction_uses_the_actual_subcommand() {
    for args in [
        "terraform destroy",
        "terraform -chdir=infra apply -destroy",
        "terraform apply -destroy=true",
        "pulumi destroy",
        "pulumi -C infra destroy --yes",
        "cdk destroy Stack",
        "cdk destroy --force Stack",
    ] {
        assert_danger(args, InfrastructureDestroy);
        let (program, rest) = args.split_once(' ').expect("subcommand supplied");
        assert_danger(
            &format!("command timeout 3 /usr/bin/'{program}' {rest}"),
            InfrastructureDestroy,
        );
    }
}

#[test]
fn regular_operations_and_literal_danger_text_stay_clear() {
    for command in [
        "echo 'git reset --hard'",
        "grep 'terraform destroy' file",
        "# git clean -f\necho ok",
        "cat <<'LITERAL'\n$(git push --force)\nLITERAL",
        "git checkout other",
        "git checkout -b fresh",
        "git switch other",
        "git switch -c fresh",
        "git restore --help",
        "git clean -n",
        "git clean -fn",
        "git push --dry-run --force origin main",
        "git push -n origin :refs/heads/topic",
        "git push origin :",
        "git push '+server' main",
        "git push --repo=original '+server' main",
        "git commit -m --amend",
        "git commit -qm--amend",
        "git commit -m message -- --amend",
        "terraform plan -destroy",
        "terraform apply -destroy=false",
        "terraform destroy -help",
        "pulumi destroy --help",
        "pulumi destroy --preview-only",
        "cdk destroy --help",
        "git rebase -i HEAD~3",
        "git filter-branch --force -- --all",
        "git filter-repo --force",
    ] {
        let analysis = analyze(command);
        assert!(
            analysis.dangerous.is_empty() && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
        assert!(!analysis.requires_classifier, "{command}: {analysis:?}");
    }
}

#[test]
fn opaque_or_contradictory_invocations_report_incomplete_evidence() {
    for command in [
        "GIT reset --hard",
        "git Reset --hard",
        "./git reset --hard",
        "git -c 'alias.boom=!git reset --hard' boom",
        "git unknown-alias",
        "git -- reset --hard",
        "git -C",
        "git reset --hard --help",
        "git reset --hard --soft",
        "git rebase --exec 'unreviewed script' HEAD~3",
        "git filter-branch --tree-filter 'unreviewed script' HEAD",
        "git checkout -b fresh -B reset",
        "git switch --quiet --bogus other",
        "git restore --",
        "git push --unknown --dry-run origin main",
        "terraform apply -destroy -refresh-only",
        "terraform apply tfplan",
        "wreck() { echo opaque; }; wreck",
        "bash -c \"$(base64 -d encoded)\"",
    ] {
        let analysis = analyze(command);
        assert!(!analysis.issues.is_empty(), "{command}: {analysis:?}");
        assert!(!analysis.requires_classifier, "{command}: {analysis:?}");
    }
    for command in [
        "GIT reset --hard",
        "git Reset --hard",
        "./git reset --hard",
        "git -- reset --hard",
        "git reset --hard --help",
    ] {
        assert!(analyze(command).dangerous.is_empty(), "{command}");
    }
}

#[test]
fn only_the_listed_routine_builds_require_the_classifier() {
    for command in [
        "cargo check",
        "cargo build --release",
        "cargo test",
        "cargo fmt",
        "cargo clippy",
        "go build",
        "go test ./...",
        "go vet",
        "npm test",
        "pnpm test",
        "yarn test",
        "pytest -q",
        "npm run test",
        "npm run build",
        "npm ci",
        "pnpm lint",
        "yarn run typecheck",
        "python3 -m pytest -q",
        "uv run pytest",
        "cargo tree -p tools",
        "cargo metadata --format-version 1 --no-deps",
        "command /usr/bin/carg'o' check",
    ] {
        let analysis = analyze(command);
        assert!(analysis.requires_classifier, "{command}: {analysis:?}");
        assert!(
            analysis.dangerous.is_empty() && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
    for command in [
        "cargo lint",
        "cargo +stable rogue",
        "go run .",
        "npm exec test",
        "npx test",
        "pnpm dlx test",
        "yarn dlx test",
        "npm run arbitrary",
        "npm run build -- --config /outside",
        "uv run --script file.py",
        "cargo metadata --manifest-path ../Cargo.toml",
        "python3 -m pytest -p custom",
        "pnpm --dir ../ lint",
        "python -c pass",
        "unknown-runner test",
    ] {
        let analysis = analyze(command);
        assert!(!analysis.requires_classifier, "{command}: {analysis:?}");
        assert!(
            analysis
                .issues
                .contains(&ShellAnalysisIssue::UnknownCommand),
            "{command}: {analysis:?}"
        );
    }
}

#[test]
fn explicit_go_launchers_are_incomplete_without_losing_shell_evidence() {
    for command in [
        "go test -exec custom-launcher ./...",
        "go test ./... --exec='custom-launcher option'",
        "go test -toolexec=custom-launcher ./...",
        "go test -run -- -exec custom-launcher ./...",
        "go build -toolexec custom-launcher ./...",
        "go build --toolexec=custom-launcher ./...",
        "go vet -toolexec custom-launcher ./...",
    ] {
        let analysis = analyze(command);
        assert!(
            !analysis.requires_classifier && !analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
    for command in [
        "go test -run '-exec' ./...",
        "go test -ldflags=-toolexec ./...",
        "go test -v ./... -- -exec custom-argument",
        "go test -v -- -toolexec custom-argument",
        "go test ./... -args -exec custom-argument",
        "go build -v -- -toolexec custom-argument",
    ] {
        let analysis = analyze(command);
        assert!(
            analysis.requires_classifier && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
    let analysis = analyze("go test -exec \"$(cat .env)\" > .env");
    assert!(
        !analysis.requires_classifier && analysis.issues.contains(&ShellAnalysisIssue::DynamicPath),
        "{analysis:?}"
    );
    for kind in [Read, Edit] {
        assert!(
            analysis
                .files
                .iter()
                .any(|f| f.kind == kind && f.path == Path::new("/repo/.env")),
            "{kind:?}: {analysis:?}"
        );
    }
}

#[test]
fn go_test_boolean_aliases_keep_argument_forwarding_delimiters() {
    for command in [
        "go test ./... -test.v -args -exec custom-argument",
        "go test -test.short -- -exec custom-argument",
        "go test --test.failfast --args --exec=custom-argument",
    ] {
        let analysis = analyze(command);
        assert!(
            analysis.requires_classifier && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
    for command in [
        "go test -test.run -- -exec custom-launcher ./...",
        "go test -test.run -args -exec custom-launcher ./...",
        "go test -test.v -exec custom-launcher ./...",
        "go test -test.unmodeled -- -exec custom-launcher ./...",
    ] {
        let analysis = analyze(command);
        assert!(
            !analysis.requires_classifier && !analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
}

#[test]
fn go_vet_custom_analyzer_is_found_before_normal_flag_parsing() {
    for command in [
        "go vet -vettool custom-analyzer ./...",
        "go vet -- --vettool=custom-analyzer",
        "go vet -tags -vettool custom-analyzer",
    ] {
        let analysis = analyze(command);
        assert!(
            !analysis.requires_classifier && !analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
    }
}

#[test]
fn routine_builds_keep_shell_file_accesses_and_dangerous_substitutions() {
    let command = "cargo test \"$(cat .env)\" > .env $(git reset --hard)";
    assert_danger(command, GitDiscard);
    let analysis = analyze(command);
    assert!(analysis.requires_classifier, "{analysis:?}");
    assert!(
        analysis.issues.contains(&ShellAnalysisIssue::DynamicPath),
        "{analysis:?}"
    );
    for kind in [Read, Edit] {
        assert!(
            analysis
                .files
                .iter()
                .any(|f| f.kind == kind && f.path == Path::new("/repo/.env")),
            "{kind:?}: {analysis:?}"
        );
    }
    assert_danger("git -C \"$UNRESOLVED\" reset --hard", GitDiscard);
    assert_danger("git commit -m \"$UNRESOLVED\" --amend", GitRewrite);
    assert!(analyze("git push \"$UNRESOLVED\" +topic:topic")
        .issues
        .contains(&ShellAnalysisIssue::DynamicPath));
    assert!(analyze("git push \"$UNRESOLVED\" +topic:topic")
        .dangerous
        .is_empty());
}
