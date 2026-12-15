use std::path::Path;
use tools::{
    analyze_shell_command, BackendShell, ReadonlyEnvPolicy,
    ShellAccessKind::{Edit, Read},
    ShellAnalysis, ShellAnalysisContext, ShellAnalysisIssue, ShellDestinationMode,
    ShellEnvironmentEvidence,
    ShellPathExtent::{Entry, Tree},
    ShellTransferKind,
};

fn analyze(command: &str) -> ShellAnalysis {
    analyze_with(
        command,
        None,
        &BackendShell::Bash {
            program: "bash".into(),
        },
    )
}

fn analyze_with(
    command: &str,
    issue: Option<ShellAnalysisIssue>,
    shell: &BackendShell,
) -> ShellAnalysis {
    analyze_shell_command(
        command,
        &ShellAnalysisContext {
            cwd: Path::new("/repo"),
            exports: &[("FIXED".into(), "fixed file".into())],
            shell,
            environment: &ShellEnvironmentEvidence::for_analysis_test(
                ReadonlyEnvPolicy::CleanIsolated,
                issue,
            ),
        },
    )
}

#[test]
fn recognizes_operand_roles_and_redirections() {
    for (cmd, expected) in [
        ("cat 'a é' b\\ c -- -d", vec![(Read, "a é", Entry),(Read, "b c",Entry),(Read, "-d", Entry)]),
        ("head -n 2 a; tail -c +1 b; wc -l c", vec![(Read,"a",Entry),(Read,"b",Entry),(Read,"c",Entry)]),
        ("grep -e pattern -f patterns -- in; rg -n expr dir",vec![(Read,"patterns",Entry),(Read,"in",Entry),(Read,"dir",Tree)]),
        ("rm -rf old; mkdir new; rmdir empty; touch f; tee -a log",vec![(Edit,"old",Tree),(Edit,"new",Entry),(Edit,"empty",Entry),(Edit,"f",Entry),(Edit,"log",Entry)]),
        ("sort -o sorted in; dd if=src of=dst bs=1; uniq a b",vec![(Edit,"sorted",Entry),(Read,"in",Entry),(Read,"src",Entry),(Edit,"dst",Entry),(Read,"a",Entry),(Edit,"b",Entry)]),
        ("cat < in > out; echo >> log; echo >| clob; echo &> both; echo &>> more; echo >& both2; echo 2>&1 4>&- 3<&0",vec![(Read,"in",Entry),(Edit,"out",Entry),(Edit,"log",Entry),(Edit,"clob",Entry),(Edit,"both",Entry),(Edit,"more",Entry),(Edit,"both2",Entry)]),
        ("sed --in-place 's/a/b/g' input",vec![(Read,"input",Entry),(Edit,"input",Entry)]),
        ("sed 'r data' input; sed 'w out' file",vec![(Read,"data",Entry),(Read,"input",Entry),(Edit,"out",Entry),(Read,"file",Entry)]),
        ("awk '{print $0 > \"out\"}' input",vec![(Edit,"out",Entry),(Read,"input",Entry)]),
    ] {
        let result = analyze(cmd);
        assert!(result.issues.is_empty(), "{cmd}: {:?}", result.issues);
        assert_eq!(result.files.len(), expected.len(), "{cmd}: {:?}", result.files);
        for (kind,path,extent) in expected {
            assert!(result.files.iter().any(|f| f.kind==kind && f.path==Path::new("/repo").join(path) && f.extent==extent), "{cmd}: {:?}", result.files);
        }
    }
}

#[test]
fn transfers_keep_read_indices_and_destination_modes() {
    for (cmd, kind, mode, recursive) in [
        (
            "cp -R a b dir",
            ShellTransferKind::Copy,
            ShellDestinationMode::Infer,
            true,
        ),
        (
            "mv -t dir a b",
            ShellTransferKind::Move,
            ShellDestinationMode::Directory,
            true,
        ),
        (
            "install -T a dir",
            ShellTransferKind::Install,
            ShellDestinationMode::Exact,
            false,
        ),
    ] {
        let r = analyze(cmd);
        assert!(r.issues.is_empty(), "{cmd}: {:?}", r.issues);
        let d = &r.deferred_writes[0];
        assert_eq!((d.kind, d.mode), (kind, mode));
        assert_eq!(d.destination, Path::new("/repo/dir"));
        let sources: Vec<_> = d.source_accesses.iter().map(|i| &r.files[*i]).collect();
        assert_eq!(
            sources.len(),
            if cmd.starts_with("install") { 1 } else { 2 }
        );
        for (s, p) in sources.iter().zip(["a", "b"]) {
            assert_eq!(
                (s.kind, &s.path, s.extent),
                (
                    Read,
                    &Path::new("/repo").join(p),
                    if recursive { Tree } else { Entry }
                )
            );
            if kind == ShellTransferKind::Move {
                assert!(r.files.iter().any(|f| f.path == s.path && f.kind == Edit));
            }
        }
        assert!(r
            .files
            .iter()
            .any(|f| f.path == d.destination && f.kind == Edit));
    }
}

#[test]
fn scopes_wrappers_and_literals() {
    for (cmd, p) in [
        ("cd dir && cat file", "dir/file"),
        ("(cd dir && cat sub); cat file", "file"),
        ("git -C dir status; cat file", "file"),
        ("pushd dir && cat file", "dir/file"),
        ("command env nice -n 2 timeout 3 sh -c 'cat file'", "file"),
        ("echo \"$(cat inside)\"", "inside"),
        ("cat <(cat inside)", "inside"),
        ("cat <<EOF2\n$(cat hidden)\nEOF2", "hidden"),
        ("cat \"$FIXED\"", "fixed file"),
        ("F=local; cat \"$F\"", "local"),
    ] {
        assert!(
            analyze(cmd)
                .files
                .iter()
                .any(|f| f.path == Path::new("/repo").join(p)),
            "{cmd}: {:?}",
            analyze(cmd)
        );
    }
    let result = analyze("cat <<'HERE'\n$(cat ignored)\nHERE\n# cat ignored");
    assert!(
        result.files.is_empty() && result.issues.is_empty(),
        "{result:?}"
    );
    let r = analyze("cd missing; cat file");
    assert!(
        r.files.iter().any(|f| f.path == Path::new("/repo/file"))
            || r.issues.contains(&ShellAnalysisIssue::UnknownCwd)
    );
}

#[test]
fn incomplete_inputs_keep_known_paths() {
    for cmd in [
        "cat --unknown -- .env",
        "cat *.txt .env",
        "cat {a,b} .env",
        "cat \"$UNSET\" .env",
        "unknown; cat .env",
        "eval code; cat .env",
        "python -c code; cat .env",
        "env --odd; cat .env",
        "awk '{print > dest}' .env",
        "awk '{system($0)}' .env",
        "sed 'e cmd' .env",
        "sed -f script .env",
        "for i in a; do cat .env; done",
    ] {
        let r = analyze(cmd);
        assert!(!r.issues.is_empty(), "{cmd}");
        assert!(
            r.files
                .iter()
                .any(|f| f.kind == Read && f.path == Path::new("/repo/.env")),
            "{cmd}: {:?}",
            r.files
        );
    }
}

#[test]
fn previous_or_concurrent_mutations_invalidate_later_proof() {
    for cmd in [
        "ln -sf .env alias; cat alias",
        "mv dir gone; cat dir/f",
        "rm -r dir; mkdir dir; cat dir/f",
        "cat alias | ln -sf .env alias",
        "(rm dir) & cat dir/f",
    ] {
        let r = analyze(cmd);
        assert!(
            r.issues.contains(&ShellAnalysisIssue::IdentityMutation),
            "{cmd}: {:?}",
            r.issues
        );
        assert!(
            r.files
                .iter()
                .any(|f| f.kind == Read && f.identity_invalidated),
            "{cmd}: {:?}",
            r.files
        );
    }
    let soft = analyze("ln -s secret alias");
    assert!(!soft.files.iter().any(|f| f.kind == Read));
    assert!(analyze("ln secret alias")
        .files
        .iter()
        .any(|f| f.kind == Read && f.path == Path::new("/repo/secret")));
}

#[test]
fn zero_access_environment_and_limits() {
    for cmd in ["echo ok", "printf '%s' ok", "test 1 = 1"] {
        assert!(analyze(cmd).issues.is_empty());
        assert!(analyze_with(
            cmd,
            Some(ShellAnalysisIssue::StartupEnvironmentUnverified),
            &BackendShell::PosixSh {
                program: "sh".into()
            }
        )
        .issues
        .contains(&ShellAnalysisIssue::StartupEnvironmentUnverified));
    }
    assert!(analyze_with("echo ok", None, &BackendShell::Unknown)
        .issues
        .contains(&ShellAnalysisIssue::UnsupportedDialect));
    for n in [8, 9] {
        let r = analyze(&format!("{}cat f", "command ".repeat(n)));
        assert_eq!(
            r.issues.contains(&ShellAnalysisIssue::AnalysisLimit),
            n == 9
        );
    }
    for n in [256, 257] {
        let r = analyze(&format!("cat {}", vec!["f"; n].join(" ")));
        assert_eq!(
            r.issues.contains(&ShellAnalysisIssue::AnalysisLimit),
            n == 257
        );
        assert_eq!(r.files.len(), 256);
    }
    let command = "(cat x | cat y); ".repeat(1600);
    let start = std::time::Instant::now();
    let r = analyze(&command);
    eprintln!(
        "{} byte bounded shell fixture: {:?}",
        command.len(),
        start.elapsed()
    );
    assert!(r.issues.contains(&ShellAnalysisIssue::AnalysisLimit));
    assert!(start.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn operands_after_redirects_and_nested_brace_expansion() {
    for cmd in ["cat > log .env", "cat <<'END' .env\npayload\nEND"] {
        let r = analyze(cmd);
        assert!(
            r.files
                .iter()
                .any(|f| f.kind == Read && f.path == Path::new("/repo/.env")),
            "{cmd} {r:?}"
        );
    }
    assert!(analyze("cat pre{a,b}post")
        .issues
        .contains(&ShellAnalysisIssue::DynamicPath));
    assert!(analyze("cd sub && cat here").issues.is_empty());
    let r = analyze("cd sub; cat here");
    for p in ["/repo/here", "/repo/sub/here"] {
        assert!(r.files.iter().any(|f| f.path == Path::new(p)));
    }
}

#[test]
fn unsupported_options_stay_incomplete_and_keep_independent_evidence() {
    for name in [
        "cat", "head", "tail", "wc", "grep", "rg", "cp", "mv", "install", "rm", "mkdir", "rmdir",
        "touch", "tee", "ln", "sort", "dd", "uniq", "sed", "awk", "nice", "nohup", "timeout",
        "command", "env",
    ] {
        let command = format!("{name} --unmodeled-option > .env");
        let r = analyze(&command);
        assert!(!r.issues.is_empty(), "{name}");
        assert!(
            r.files
                .iter()
                .any(|f| f.path == Path::new("/repo/.env") && f.kind == Edit),
            "{name}"
        );
    }
    for cmd in [
        "sed 's/a/b/gw .env' input",
        "sed 'p; w .env' input",
        "awk 'BEGIN{print \"x\" > \".env\";system(\"id\")}' input",
    ] {
        let r = analyze(cmd);
        assert!(
            r.files
                .iter()
                .any(|f| f.path == Path::new("/repo/.env") && f.kind == Edit),
            "{cmd} {r:?}"
        );
    }
    let r = analyze("bash -c 'cat .env'; nohup cat .env");
    assert_eq!(
        r.files
            .iter()
            .filter(|f| f.path == Path::new("/repo/.env"))
            .count(),
        2
    );
    let r = analyze("cat one | cat two; cp -t dir x y");
    assert!(r.candidate_count > r.files.len() + r.deferred_writes.len());
    let r = analyze("cat f; >temp; cp a temp");
    assert!(r.deferred_writes[0].identity_invalidated);
}

#[test]
fn implicit_link_destination_preserves_source_and_created_name() {
    let r = analyze("ln /sensitive/source");
    assert!(r
        .files
        .iter()
        .any(|f| f.kind == Read && f.path == Path::new("/sensitive/source")));
    assert!(r
        .files
        .iter()
        .any(|f| f.kind == Edit && f.path == Path::new("/repo/source")));
}

#[test]
fn review_subshell_variables_and_cwd_stay_local() {
    for cmd in [
        "F=.env; (F=public) && cat \"$F\"",
        "(cd public) && cat .env",
    ] {
        let r = analyze(cmd);
        assert_eq!(
            r.files.iter().map(|f| &f.path).collect::<Vec<_>>(),
            vec![&Path::new("/repo/.env")],
            "{cmd} {r:?}"
        );
    }
}

#[test]
fn review_external_builtin_names_cannot_change_the_parent() {
    for cmd in [
        "/usr/bin/cd public && cat .env",
        "/bin/pushd public && cat .env",
        "/bin/command cd public && cat .env",
    ] {
        let r = analyze(cmd);
        assert!(
            r.files.iter().any(|f| f.path == Path::new("/repo/.env")),
            "{cmd} {r:?}"
        );
        assert!(
            !r.files
                .iter()
                .any(|f| f.path == Path::new("/repo/public/.env")),
            "{cmd}"
        );
    }
}

#[test]
fn review_sed_in_place_preserves_bsd_gnu_scripts_and_backups() {
    for (cmd, paths) in [
        (
            "sed -i '' 'r .env' public",
            vec![(Read, ".env"), (Edit, "public")],
        ),
        (
            "sed -i .bak 'w .env' public",
            vec![(Edit, ".env"), (Edit, "public.bak")],
        ),
        (
            "sed -i.bak 's/a/b/' public",
            vec![(Read, "public"), (Edit, "public.bak")],
        ),
        (
            "sed --in-place=.bak -e p public",
            vec![(Edit, "public.bak")],
        ),
    ] {
        let r = analyze(cmd);
        for (kind, path) in paths {
            assert!(
                r.files
                    .iter()
                    .any(|f| f.kind == kind && f.path == Path::new("/repo").join(path)),
                "{cmd}: {r:?}"
            );
        }
    }
}

#[test]
fn review_uniq_literal_output_dash() {
    let r = analyze("uniq - -");
    assert!(r
        .files
        .iter()
        .any(|f| f.kind == Edit && f.path == Path::new("/repo/-")));
    assert!(r.files.iter().all(|f| f.kind != Read));
}

#[test]
fn review_mkdir_parents_candidates() {
    let r = analyze("mkdir -p .env/deep/leaf");
    for path in [".env", ".env/deep", ".env/deep/leaf"] {
        assert!(
            r.files
                .iter()
                .any(|f| f.kind == Edit && f.path == Path::new("/repo").join(path)),
            "{r:?}"
        );
    }
    assert_eq!(r.files.len(), 3);
    assert!(r
        .files
        .iter()
        .all(|f| f.path.starts_with("/repo/.env") && f.create_if_missing));
    let r = analyze("mkdir -p /outer/inner");
    assert_eq!(r.files.len(), 2);
    assert!(r.files.iter().all(|f| f.create_if_missing));
    let ordinary = analyze("mkdir ./leaf");
    assert!(!ordinary.files[0].create_if_missing);
    let command = format!("cat {}; cd sub; mkdir -p a/b", vec!["x"; 255].join(" "));
    let r = analyze(&command);
    assert!(r.issues.contains(&ShellAnalysisIssue::AnalysisLimit));
    assert!(r
        .files
        .iter()
        .filter(|f| f.kind == Edit)
        .all(|f| f.create_if_missing));
}

#[test]
fn review_transfer_pairs_every_possible_working_directory() {
    for name in ["cp", "mv", "install"] {
        let r = analyze(&format!("cd sub; {name} data target"));
        assert_eq!(r.deferred_writes.len(), 2, "{name} {r:?}");
        for dir in ["/repo", "/repo/sub"] {
            let op = r
                .deferred_writes
                .iter()
                .find(|op| op.destination == Path::new(dir).join("target"))
                .unwrap();
            assert_eq!(op.source_accesses.len(), 1);
            assert_eq!(
                r.files[op.source_accesses[0]].path,
                Path::new(dir).join("data")
            );
        }
        assert!(r.candidate_count >= r.files.len() + r.deferred_writes.len());
    }
}

#[test]
fn review_cat_long_flags_keep_the_following_operand() {
    for flag in [
        "--number",
        "--number-nonblank",
        "--show-all",
        "--show-ends",
        "--show-nonprinting",
        "--show-tabs",
        "--squeeze-blank",
        "--unknown",
    ] {
        let r = analyze(&format!("cat {flag} .env"));
        assert!(
            r.files
                .iter()
                .any(|f| f.kind == Read && f.path == Path::new("/repo/.env")),
            "{flag}: {r:?}"
        );
        assert_eq!(
            r.issues.contains(&ShellAnalysisIssue::UnsupportedOptions),
            flag == "--unknown"
        );
    }
}

#[test]
fn round_two_implicit_link_basename_depends_on_cwd_for_absolute_sources() {
    for option in ["", "-s"] {
        let r = analyze(&format!("cd maybe; ln {option} /elsewhere/.env"));
        for target in ["/repo/.env", "/repo/maybe/.env"] {
            assert!(
                r.files
                    .iter()
                    .any(|f| f.kind == Edit && f.path == Path::new(target)),
                "{option}: {r:?}"
            );
        }
        assert_eq!(
            r.files
                .iter()
                .any(|f| f.kind == Read && f.path == Path::new("/elsewhere/.env")),
            option.is_empty()
        );
        assert!(r.issues.contains(&ShellAnalysisIssue::UnknownCwd));
        assert!(r.candidate_count > r.files.len());
    }
}

#[test]
fn round_two_sed_line_length_preserves_the_script_role() {
    for option in [
        "-l 80",
        "-l80",
        "--line-length 80",
        "--line-length=80",
        "-nl80",
    ] {
        for (op, kind) in [("r", Read), ("w", Edit)] {
            let r = analyze(&format!("sed {option} '{op} .env' input"));
            assert!(
                r.files
                    .iter()
                    .any(|f| f.kind == kind && f.path == Path::new("/repo/.env")),
                "{option}: {r:?}"
            );
            assert!(r
                .files
                .iter()
                .any(|f| f.kind == Read && f.path == Path::new("/repo/input")));
            assert!(r.files.iter().all(|f| f.path != Path::new("/repo/80")));
        }
    }
    let bsd = analyze("sed -l 'r .env' input");
    assert!(bsd
        .files
        .iter()
        .any(|f| f.kind == Read && f.path == Path::new("/repo/.env")));
    assert!(analyze("sed --line-length")
        .issues
        .contains(&ShellAnalysisIssue::UnsupportedOptions));
}

#[test]
fn auto_inspections_require_literal_git_arguments_and_bind_paths() {
    for command in [
        "git diff",
        "git diff --stat",
        "git status && git diff",
        "git diff | head -n 20",
        "git rev-parse --show-toplevel",
        "git branch --show-current",
        "git branch -a",
        "git diff HEAD~1..HEAD",
        "git log -3 --pretty=oneline",
        "git log -1 --format=%s",
        "cd src && git diff file.rs",
        "git ls-files",
        "git -C . diff",
        "cd . && git diff",
        "git status --short",
        "git log --oneline -10",
        "git log -n 5 --oneline",
        "git status -sb",
        "git show HEAD",
        "git diff --cached -- src/lib.rs",
        "cd /repo && git diff docs/acp/usage.md",
    ] {
        let analysis = analyze(command);
        assert!(
            analysis.git_inspection && analysis.issues.is_empty(),
            "{command}: {analysis:?}"
        );
        assert!(analysis.files.iter().all(|access| access.kind == Read));
    }
    for cmd in [
        "git diff --word-diff=color -- file.txt",
        "git blame -L 1,20 -- file.txt",
        "rg --line-number needle file.txt",
    ] {
        let review = analyze(cmd);
        assert!(
            review.requires_classifier && review.issues.is_empty(),
            "{cmd}: {review:?}"
        );
        assert_eq!(review.files[0].path, Path::new("/repo/file.txt"));
    }
    let diff = analyze("cd /repo && git diff docs/acp/usage.md");
    assert_eq!(diff.files[0].path, Path::new("/repo/docs/acp/usage.md"));
    assert_eq!(diff.safety, tools::ShellCommandSafety::Unknown);
    for command in [
        "git blame --contents alternate.txt file.txt",
        "git blame -L 1,2 ../outside",
        "git diff --output=patch",
        "git diff -o patch",
        "git diff --ext-diff",
        "git diff --textconv",
        "git diff --no-index a b",
        "git diff -- ../outside",
        "git diff -- :(glob)*",
        "git show --format=%G?",
        "git log --format=%+GS",
        "git diff HEAD~1...HEAD",
        "git log --pretty=custom",
        "cd ../outside && git diff",
        "git diff > file",
        "git diff ; echo extra",
        "git diff &",
        "cd /other && git diff",
        "cd /repo || git diff",
        "env git diff",
        "git -c core.fsmonitor=custom diff",
        "git diff $(echo file)",
        "bash -c 'git diff'",
    ] {
        assert!(!analyze(command).git_inspection, "{command}");
    }
}

#[test]
fn only_plain_unmodeled_invocations_are_sent_for_automatic_review() {
    for cmd in [
        "custom-linter --help",
        "custom-linter --version",
        "command -v cargo",
        "which cargo && cargo --version",
        "date +%F",
        "nl -ba README.md | sed -n '1,40p'",
        "rg --hidden -n foo src",
        "rg foo . | cut -d: -f1 | sort -u",
        "rustfmt --check src/main.rs",
        "file README.md",
        "du -sh src",
        "df -h .",
        "uname -a",
    ] {
        let a = analyze(cmd);
        assert!(a.requires_classifier && a.issues.is_empty(), "{cmd}: {a:?}");
    }
    for cmd in [
        "custom-linter ../private",
        "custom-linter $input",
        "env custom-linter",
        "custom-linter | cat",
        "custom-linter > file",
        "custom-linter &",
        "unknown; true",
        "go test -exec=other",
        "git -c core.fsmonitor=custom status",
        "cd /other && custom-linter",
    ] {
        let a = analyze(cmd);
        assert!(!a.issues.is_empty(), "{cmd}: {a:?}");
    }
}

#[test]
fn informational_reads_do_not_hide_writes_or_inherited_rg_configuration() {
    for cmd in [
        "ls -la src",
        "which cargo",
        "cargo --version",
        "rg --files",
        "rg -n foo src -g '*.rs'",
        "find . -name Cargo.toml",
    ] {
        let analysis = analyze(cmd);
        assert!(analysis.issues.is_empty(), "{cmd}: {analysis:?}");
    }
    for cmd in [
        "find -delete",
        "find . -exec echo test \\;",
        "unrecognized --remove-all",
        "custom-linter",
    ] {
        assert!(!analyze(cmd).issues.is_empty(), "{cmd}");
    }
    let result = analyze_shell_command(
        "rg -l first.rs second.rs",
        &ShellAnalysisContext {
            cwd: Path::new("/repo"),
            exports: &[("RIPGREP_CONFIG_PATH".into(), "cfg".into())],
            shell: &BackendShell::Bash {
                program: "bash".into(),
            },
            environment: &ShellEnvironmentEvidence::for_analysis_test(
                ReadonlyEnvPolicy::CleanIsolated,
                None,
            ),
        },
    );
    assert!(result
        .issues
        .contains(&ShellAnalysisIssue::SearchConfiguration));
}
