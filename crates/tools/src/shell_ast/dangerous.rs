//! Approval evidence from a decoded invocation. Wrapper handling belongs to the AST walker.

use std::borrow::Cow;

use super::{
    access::DangerousShellKind::{self, *},
    is_git_commit_value_option,
};

// A shell argument cannot contain a NUL. Preserve unresolved argv slots even when their
// contents are unavailable, especially the required values of known options.
pub(super) const UNRESOLVED: &str = "\0";

#[derive(Default)]
pub(super) struct CommandReview {
    pub(super) danger: Option<DangerousShellKind>,
    pub(super) routine_build: bool,
    pub(super) unsupported_semantics: bool,
}

impl CommandReview {
    fn unsupported() -> Self {
        Self {
            unsupported_semantics: true,
            ..Self::default()
        }
    }
}

// These entry points can execute project code. They always need classifier
// review. Do not infer that arbitrary scripts, launchers or config overrides
// are equivalent to a local task just because their first word looks familiar.
fn project_task(name: &str, args: &[Cow<'_, str>]) -> bool {
    let args: Vec<&str> = args.iter().map(AsRef::as_ref).collect();
    let task = |s: &str| {
        matches!(
            s,
            "build" | "check" | "test" | "lint" | "typecheck" | "type-check" | "format"
        )
    };
    let test_flags = |flags: &[&str]| {
        flags.iter().all(|flag| {
            matches!(
                *flag,
                "-q" | "-v"
                    | "-vv"
                    | "-x"
                    | "--quiet"
                    | "--verbose"
                    | "--collect-only"
                    | "--disable-warnings"
            )
        })
    };
    match (name, args.as_slice()) {
        ("cargo", ["metadata", flags @ ..]) => {
            let mut flags = flags.iter().copied();
            while let Some(flag) = flags.next() {
                match flag {
                    "--no-deps" | "--locked" | "--offline" | "--frozen" | "--format-version=1" => {}
                    "--format-version" if flags.next() == Some("1") => {}
                    _ => return false,
                }
            }
            true
        }
        ("cargo", ["tree"] | ["tree", "--workspace"]) => true,
        ("cargo", ["tree", "-p" | "--package", package]) => {
            !package.starts_with('-')
                && !package.is_empty()
                && package
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        }
        ("npm" | "pnpm" | "yarn", ["run", script]) | ("pnpm" | "yarn", [script]) => task(script),
        ("npm", ["ci"] | ["ci", "--ignore-scripts"]) => true,
        ("python" | "python3", ["-m", "pytest", flags @ ..])
        | ("uv", ["run", "pytest", flags @ ..]) => test_flags(flags),
        _ => false,
    }
}

pub(super) fn classify_command(argv: &[Cow<'_, str>]) -> CommandReview {
    let Some((command, args)) = argv.split_first() else {
        return CommandReview::unsupported();
    };
    let subcommand = args.first().map(AsRef::as_ref);
    match (command.as_ref(), subcommand) {
        ("git", _) => git(args),
        ("terraform", _) => terraform(args),
        (name @ ("pulumi" | "cdk"), _) => infrastructure(name, args),
        ("go", Some(verb @ ("build" | "test" | "vet"))) => {
            let launcher = go_has_launcher(verb, &args[1..]);
            CommandReview {
                routine_build: !launcher,
                unsupported_semantics: launcher,
                ..CommandReview::default()
            }
        }
        ("cargo", Some("check" | "build" | "test" | "fmt" | "clippy"))
        | ("npm" | "pnpm" | "yarn", Some("test"))
        | ("pytest", _) => CommandReview {
            routine_build: true,
            ..CommandReview::default()
        },
        (name, _) if project_task(name, args) => CommandReview {
            routine_build: true,
            ..CommandReview::default()
        },
        _ => CommandReview::unsupported(),
    }
}

fn go_has_launcher(verb: &str, args: &[Cow<'_, str>]) -> bool {
    // Go vet probes the custom tool before its normal flag parser runs.
    if verb == "vet"
        && args.iter().any(|arg| {
            let name = arg.split_once('=').map_or(arg.as_ref(), |(name, _)| name);
            matches!(name, "-vettool" | "--vettool")
        })
    {
        return true;
    }

    let mut args = args.iter().map(AsRef::as_ref);
    let mut may_consume_separator = false;
    while let Some(arg) = args.next() {
        let separator = arg == "--" || (verb == "test" && matches!(arg, "-args" | "--args"));
        if separator && !may_consume_separator {
            break;
        }
        may_consume_separator = false;
        let Some(flag) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) else {
            continue;
        };
        let (name, has_value) = flag
            .split_once('=')
            .map_or((flag, false), |(n, _)| (n, true));
        if matches!(name, "exec" | "toolexec") {
            return true;
        }
        if has_value || separator {
            continue;
        }
        if go_flag_takes_value(verb, name) {
            args.next();
        } else {
            // An unfamiliar option may consume the next token as its value.
            may_consume_separator = !go_flag_is_boolean(verb, name);
        }
    }
    false
}

fn go_flag_is_boolean(verb: &str, name: &str) -> bool {
    matches!(
        name,
        "a" | "asan"
            | "buildvcs"
            | "cover"
            | "json"
            | "linkshared"
            | "modcacherw"
            | "msan"
            | "n"
            | "race"
            | "trimpath"
            | "v"
            | "work"
            | "x"
    ) || (verb == "test"
        && (name == "c"
            || matches!(
                name.strip_prefix("test.").unwrap_or(name),
                "artifacts" | "benchmem" | "failfast" | "fullpath" | "short" | "v"
            )))
}

fn go_flag_takes_value(verb: &str, name: &str) -> bool {
    matches!(
        name,
        "C" | "asmflags"
            | "buildmode"
            | "compiler"
            | "covermode"
            | "coverpkg"
            | "gcflags"
            | "gccgoflags"
            | "installsuffix"
            | "ldflags"
            | "mod"
            | "modfile"
            | "overlay"
            | "p"
            | "pgo"
            | "pkgdir"
            | "tags"
            | "debug-actiongraph"
            | "debug-runtime-trace"
            | "debug-trace"
    ) || matches!(
        (verb, name),
        ("build" | "test", "o") | ("test", "vet") | ("vet", "c")
    ) || (verb == "test"
        && matches!(
            name.strip_prefix("test.").unwrap_or(name),
            "bench"
                | "benchtime"
                | "blockprofile"
                | "blockprofilerate"
                | "count"
                | "coverprofile"
                | "cpu"
                | "cpuprofile"
                | "fuzz"
                | "fuzztime"
                | "fuzzminimizetime"
                | "list"
                | "memprofile"
                | "memprofilerate"
                | "mutexprofile"
                | "mutexprofilefraction"
                | "outputdir"
                | "parallel"
                | "run"
                | "shuffle"
                | "skip"
                | "timeout"
                | "trace"
        ))
}

fn git(mut args: &[Cow<'_, str>]) -> CommandReview {
    let mut uncertain_globals = false;
    while let Some((arg, rest)) = args.split_first() {
        match arg.as_ref() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env" => {
                let Some((value, remaining)) = rest.split_first() else {
                    return CommandReview::unsupported();
                };
                uncertain_globals |= value == UNRESOLVED
                    || arg == "--config-env"
                    || (arg == "-c"
                        && !value
                            .split_once('=')
                            .is_some_and(|(name, _)| name.eq_ignore_ascii_case("color.ui")));
                args = remaining;
                continue;
            }
            "--no-pager"
            | "-P"
            | "--bare"
            | "--no-replace-objects"
            | "--no-optional-locks"
            | "--no-lazy-fetch"
            | "--no-advice"
            | "--literal-pathspecs"
            | "--no-literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs" => {}
            "-p" | "--paginate" => uncertain_globals = true,
            "--version" | "-v" | "--help" | "-h" if rest.is_empty() => {
                return CommandReview {
                    unsupported_semantics: uncertain_globals,
                    ..CommandReview::default()
                };
            }
            value
                if value.split_once('=').is_some_and(|(flag, value)| {
                    !value.is_empty()
                        && matches!(
                            flag,
                            "--git-dir"
                                | "--work-tree"
                                | "--namespace"
                                | "--config-env"
                                | "--exec-path"
                        )
                }) =>
            {
                uncertain_globals |=
                    arg.starts_with("--config-env=") || arg.starts_with("--exec-path=");
            }
            cmd if !cmd.starts_with('-') && cmd != UNRESOLVED => {
                let mut review = git_subcommand(cmd, rest);
                review.unsupported_semantics |= uncertain_globals;
                return review;
            }
            _ => return CommandReview::unsupported(),
        }
        args = rest;
    }
    CommandReview::unsupported()
}

#[derive(Clone, Copy)]
enum OptionRole {
    Flag,
    Value,
    OpaqueValue,
    OptionalValue,
}

fn git_option(verb: &str, flag: &str) -> Option<OptionRole> {
    use OptionRole::*;

    Some(match (verb, flag) {
        (_, "h" | "--help") => Flag,
        (
            "reset" | "clean" | "checkout" | "switch" | "restore" | "stash" | "commit" | "push",
            "q" | "--quiet" | "--no-quiet",
        ) => Flag,
        (
            "reset",
            "--hard" | "--soft" | "--mixed" | "--merge" | "--keep" | "p" | "--patch" | "N"
            | "--intent-to-add",
        ) => Flag,
        ("reset" | "checkout" | "switch" | "restore", "--recurse-submodules") => OptionalValue,
        ("reset" | "checkout" | "switch" | "restore", "--no-recurse-submodules") => Flag,
        (
            "clean",
            "f" | "--force" | "--no-force" | "n" | "--dry-run" | "--no-dry-run" | "d" | "x" | "X",
        ) => Flag,
        ("clean", "e" | "--exclude") => Value,
        (
            "checkout" | "switch",
            "f"
            | "--force"
            | "--no-force"
            | "m"
            | "--merge"
            | "--no-merge"
            | "d"
            | "--detach"
            | "--guess"
            | "--no-guess"
            | "--progress"
            | "--no-progress"
            | "--no-track"
            | "--overwrite-ignore"
            | "--no-overwrite-ignore"
            | "--ignore-other-worktrees",
        ) => Flag,
        ("checkout" | "switch", "t" | "--track") => OptionalValue,
        ("checkout", "b" | "B") | ("switch", "c" | "C" | "--create" | "--force-create") => Value,
        ("checkout" | "switch", "--orphan" | "--conflict") => Value,
        (
            "checkout",
            "p" | "--patch" | "2" | "--ours" | "3" | "--theirs" | "l" | "--pathspec-file-nul",
        )
        | ("switch", "--discard-changes" | "--no-discard-changes") => Flag,
        (
            "restore",
            "S"
            | "--staged"
            | "W"
            | "--worktree"
            | "p"
            | "--patch"
            | "m"
            | "--merge"
            | "2"
            | "--ours"
            | "3"
            | "--theirs"
            | "--overlay"
            | "--no-overlay"
            | "--ignore-unmerged"
            | "--ignore-skip-worktree-bits"
            | "--pathspec-file-nul",
        ) => Flag,
        (
            "restore",
            "s" | "--source" | "--conflict" | "U" | "--unified" | "--inter-hunk-context",
        ) => Value,
        ("reset" | "checkout" | "restore" | "commit", "--pathspec-from-file") => OpaqueValue,
        (
            "commit",
            "--amend"
            | "--no-amend"
            | "--dry-run"
            | "--no-dry-run"
            | "--short"
            | "--long"
            | "--porcelain"
            | "z"
            | "--null"
            | "--no-edit"
            | "e"
            | "--edit"
            | "a"
            | "--all"
            | "i"
            | "--include"
            | "o"
            | "--only"
            | "n"
            | "--no-verify"
            | "s"
            | "--signoff"
            | "v"
            | "--verbose"
            | "--allow-empty"
            | "--allow-empty-message"
            | "--reset-author"
            | "--no-gpg-sign"
            | "--no-post-rewrite"
            | "--pathspec-file-nul",
        ) => Flag,
        ("commit", "G" | "--gpg-sign") => OptionalValue,
        ("commit", "F" | "t" | "--file" | "--template") => OpaqueValue,
        ("commit", "m" | "C" | "c") => Value,
        ("commit", flag) if is_git_commit_value_option(flag) => Value,
        (
            "push",
            "f"
            | "--force"
            | "--no-force"
            | "--force-if-includes"
            | "--no-force-if-includes"
            | "--no-force-with-lease"
            | "--mirror"
            | "--no-mirror"
            | "d"
            | "--delete"
            | "--no-delete"
            | "n"
            | "--dry-run"
            | "--no-dry-run"
            | "--all"
            | "--branches"
            | "--tags"
            | "--follow-tags"
            | "--atomic"
            | "u"
            | "--set-upstream"
            | "v"
            | "--verbose"
            | "--porcelain"
            | "--thin"
            | "--no-thin"
            | "--progress"
            | "--ipv4"
            | "4"
            | "--ipv6"
            | "6"
            | "--no-verify"
            | "--no-signed",
        ) => Flag,
        ("push", "--force-with-lease" | "--signed") => OptionalValue,
        ("push", "--repo" | "o" | "--push-option" | "--recurse-submodules") => Value,
        ("push", "--receive-pack" | "--exec") => OpaqueValue,
        (
            "status",
            "s" | "--short" | "b" | "--branch" | "--long" | "z" | "--show-stash" | "--ahead-behind"
            | "--no-ahead-behind",
        ) => Flag,
        (
            "status",
            "--porcelain" | "u" | "--untracked-files" | "--ignored" | "--ignore-submodules",
        ) => OptionalValue,
        (
            "rebase",
            "i"
            | "--interactive"
            | "--root"
            | "--continue"
            | "--skip"
            | "--abort"
            | "--quit"
            | "--autosquash"
            | "--no-autosquash"
            | "f"
            | "--force-rebase"
            | "--autostash"
            | "--no-autostash"
            | "--reapply-cherry-picks"
            | "--no-reapply-cherry-picks"
            | "--no-fork-point",
        ) => Flag,
        ("rebase", "--onto" | "--empty") => Value,
        ("rebase", "--keep-base") => Flag,
        ("rebase", "r" | "--rebase-merges") => OptionalValue,
        ("rebase", "x" | "--exec") => OpaqueValue,
        ("filter-branch" | "filter-repo", "f" | "--force") => Flag,
        ("filter-branch", "--prune-empty") | ("filter-repo", "--invert-paths" | "--dry-run") => {
            Flag
        }
        ("filter-repo", "--path" | "--path-glob" | "--path-regex" | "--refs" | "--path-rename") => {
            Value
        }
        _ => return None,
    })
}

#[derive(Default)]
struct GitArgs<'a> {
    flags: Vec<&'a str>,
    operands: Vec<&'a str>,
    separator: Option<usize>,
    unsupported: bool,
}

impl<'a> GitArgs<'a> {
    fn parse(verb: &str, args: &'a [Cow<'_, str>]) -> Self {
        let mut parsed = Self::default();
        let mut args = args.iter().map(AsRef::as_ref);
        'args: while let Some(arg) = args.next() {
            if arg == UNRESOLVED {
                // This word could be -- or a value-taking option. Earlier explicit
                // options still count, but the later roles are no longer established.
                parsed.unsupported = true;
                break;
            }
            if arg == "--" {
                parsed.separator = Some(parsed.operands.len());
                parsed.operands.extend(args);
                break;
            }
            if arg == "-" || !arg.starts_with('-') {
                parsed.operands.push(arg);
                continue;
            }
            let long = arg.starts_with("--");
            let mut remaining = if long { arg } else { &arg[1..] };
            while !remaining.is_empty() {
                let (flag, attached) = if long {
                    let (key, value) = remaining
                        .split_once('=')
                        .map_or((remaining, None), |(key, value)| (key, Some(value)));
                    remaining = "";
                    (key, value)
                } else {
                    let end = remaining
                        .char_indices()
                        .nth(1)
                        .map_or(remaining.len(), |(i, _)| i);
                    let (key, tail) = remaining.split_at(end);
                    remaining = tail;
                    (key, None)
                };
                let Some(role) = git_option(verb, flag) else {
                    parsed.unsupported = true;
                    break 'args;
                };
                match role {
                    OptionRole::Flag if attached.is_some() => {
                        parsed.unsupported = true;
                        break 'args;
                    }
                    OptionRole::Flag => {}
                    OptionRole::OptionalValue => remaining = "",
                    OptionRole::Value | OptionRole::OpaqueValue => {
                        let value = attached.or_else(|| {
                            if remaining.is_empty() {
                                args.next()
                            } else {
                                Some(remaining)
                            }
                        });
                        remaining = "";
                        if value.is_none() {
                            parsed.unsupported = true;
                            break 'args;
                        }
                        parsed.unsupported |=
                            value == Some(UNRESOLVED) || matches!(role, OptionRole::OpaqueValue);
                    }
                }
                parsed.flags.push(flag);
            }
        }
        parsed.unsupported |= parsed.operands.contains(&UNRESOLVED);
        parsed
    }

    fn has(&self, flags: &[&str]) -> bool {
        flags.iter().any(|flag| self.flags.contains(flag))
    }

    fn enabled(&self, enable: &[&str], disable: &[&str]) -> bool {
        self.flags
            .iter()
            .rev()
            .find_map(|flag| {
                if enable.contains(flag) {
                    Some(true)
                } else if disable.contains(flag) {
                    Some(false)
                } else {
                    None
                }
            })
            .unwrap_or(false)
    }
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "--help" | "-h")
}

fn git_subcommand(verb: &str, mut args: &[Cow<'_, str>]) -> CommandReview {
    if !matches!(
        verb,
        "reset"
            | "clean"
            | "checkout"
            | "switch"
            | "restore"
            | "stash"
            | "commit"
            | "push"
            | "status"
            | "rebase"
            | "filter-branch"
            | "filter-repo"
    ) {
        return CommandReview::unsupported();
    }
    if args.len() == 1 && is_help(&args[0]) {
        return CommandReview::default();
    }
    let mut stash = None;
    if verb == "stash" {
        match args.split_first() {
            None => return CommandReview::default(),
            Some((action, rest)) if matches!(action.as_ref(), "drop" | "clear") => {
                stash = Some(action.as_ref());
                args = rest;
            }
            Some((action, rest))
                if matches!(
                    action.as_ref(),
                    "list" | "show" | "pop" | "apply" | "push" | "save"
                ) && rest.is_empty() =>
            {
                return CommandReview::default();
            }
            _ => return CommandReview::unsupported(),
        }
        if args.len() == 1 && is_help(&args[0]) {
            return CommandReview::default();
        }
    }

    let parsed = GitArgs::parse(verb, args);
    if parsed.has(&["h", "--help"]) {
        // Git has several help front-ends. Only the standalone forms above are modeled.
        return CommandReview::unsupported();
    }
    let mut unsupported = parsed.unsupported;
    let operand_count = parsed.operands.len();
    let has = |flags: &[&str]| parsed.has(flags);
    let dry_run_flags: &[&str] = match verb {
        "clean" | "push" => &["n", "--dry-run"],
        "commit" => &["--dry-run"],
        _ => &[],
    };
    let dry_run = parsed.enabled(dry_run_flags, &["--no-dry-run"]);
    let danger = match verb {
        "reset" => {
            let hard = has(&["--hard"]);
            unsupported |= hard
                && (has(&[
                    "--soft",
                    "--mixed",
                    "--merge",
                    "--keep",
                    "p",
                    "--patch",
                    "N",
                    "--intent-to-add",
                    "--pathspec-from-file",
                ]) || operand_count > 1
                    || parsed.separator.is_some_and(|i| i < operand_count));
            hard.then_some(GitDiscard)
        }
        "clean" => {
            unsupported |= has(&["x"]) && has(&["X"]);
            (parsed.enabled(&["f", "--force"], &["--no-force"]) && !dry_run).then_some(GitDiscard)
        }
        "checkout" | "switch" => {
            let force = parsed.enabled(&["f", "--force"], &["--no-force"])
                || parsed.enabled(&["--discard-changes"], &["--no-discard-changes"]);
            let create = has(&["b", "c", "--create"]);
            let recreate = has(&["B", "C", "--force-create"]);
            let orphan = has(&["--orphan"]);
            let detach = has(&["d", "--detach"]);
            let paths = parsed.separator.is_some_and(|i| i < operand_count);
            let merge = parsed.enabled(&["m", "--merge"], &["--no-merge"]);
            let branch_modes = [create, recreate, orphan, detach]
                .into_iter()
                .filter(|mode| *mode)
                .count();
            unsupported |= branch_modes > 1
                || (force && merge)
                || (paths && branch_modes > 0)
                || (verb == "switch" && operand_count > 1);
            let checkout_paths = verb == "checkout"
                && (paths
                    || has(&["--pathspec-from-file"])
                    || (operand_count > 0 && has(&["2", "--ours", "3", "--theirs"]))
                    || (branch_modes == 0 && operand_count > 1));
            (force || checkout_paths).then_some(GitDiscard)
        }
        "restore" => {
            let has_paths = operand_count > 0 || has(&["--pathspec-from-file"]);
            unsupported |= !has_paths || (has(&["2", "--ours"]) && has(&["3", "--theirs"]));
            has_paths.then_some(GitDiscard)
        }
        "stash" => {
            unsupported |= if stash == Some("clear") {
                operand_count > 0 || !parsed.flags.is_empty()
            } else {
                operand_count > 1
            };
            Some(GitDiscard)
        }
        "commit" => (parsed.enabled(&["--amend"], &["--no-amend"])
            && !dry_run
            && !has(&["--short", "--long", "--porcelain", "z", "--null"]))
        .then_some(GitRewrite),
        "push" => {
            // The first positional always selects the repository, even with --repo.
            let refspecs = parsed.operands.get(1..).unwrap_or_default();
            let delete = parsed.enabled(&["d", "--delete"], &["--no-delete"]);
            let mirror = parsed.enabled(&["--mirror"], &["--no-mirror"]);
            let all = has(&["--all", "--branches"]);
            let tags = has(&["--tags"]);
            unsupported |= (delete && (tags || all || mirror || refspecs.is_empty()))
                || (all && mirror)
                || ((all || mirror) && !refspecs.is_empty());
            if dry_run {
                None
            } else if delete
                || refspecs.iter().any(|arg| {
                    let spec = arg.strip_prefix('+').unwrap_or(arg);
                    spec.strip_prefix(':').is_some_and(|dest| !dest.is_empty())
                })
            {
                Some(GitRemoteDelete)
            } else {
                (mirror
                    || parsed.enabled(&["f", "--force"], &["--no-force", "--no-mirror"])
                    || parsed.enabled(&["--force-with-lease"], &["--no-force-with-lease"])
                    || parsed.enabled(&["--force-if-includes"], &["--no-force-if-includes"])
                    || refspecs.iter().any(|arg| arg.starts_with('+')))
                .then_some(GitForcePush)
            }
        }
        _ => None,
    };
    CommandReview {
        danger,
        unsupported_semantics: unsupported,
        ..CommandReview::default()
    }
}

fn terraform(mut args: &[Cow<'_, str>]) -> CommandReview {
    if args.first().is_some_and(|arg| {
        arg.strip_prefix("-chdir=")
            .is_some_and(|path| !path.is_empty())
    }) {
        args = &args[1..];
    }
    let Some((verb, args)) = args.split_first() else {
        return CommandReview::unsupported();
    };
    if !matches!(verb.as_ref(), "apply" | "destroy" | "plan") {
        return CommandReview::unsupported();
    }
    let (mut destroy, mut refresh_only, mut unsupported) = (false, false, false);
    let mut args = args.iter().map(AsRef::as_ref);
    while let Some(arg) = args.next() {
        let Some(option) = arg.strip_prefix('-') else {
            // A saved plan can encode destruction. Its contents are outside argv.
            unsupported = true;
            break;
        };
        let option = option.strip_prefix('-').unwrap_or(option);
        let (flag, attached) = option
            .split_once('=')
            .map_or((option, None), |(f, v)| (f, Some(v)));
        match flag {
            "h" | "help" if attached.is_none() => {
                return if unsupported {
                    CommandReview::unsupported()
                } else {
                    CommandReview::default()
                };
            }
            "destroy" | "refresh-only" | "auto-approve" | "input" | "lock" | "refresh" | "json"
            | "no-color" | "compact-warnings" | "detailed-exitcode" => {
                let enabled = match attached {
                    None | Some("1" | "t" | "T" | "true" | "True" | "TRUE") => true,
                    Some("0" | "f" | "F" | "false" | "False" | "FALSE") => false,
                    Some(_) => {
                        unsupported = true;
                        break;
                    }
                };
                if flag == "destroy" {
                    destroy = enabled;
                } else if flag == "refresh-only" {
                    refresh_only = enabled;
                }
            }
            "lock-timeout" | "parallelism" | "replace" | "target" | "var" | "var-file" | "out"
            | "state" | "state-out" | "backup" => {
                let value = attached.or_else(|| args.next());
                unsupported |= matches!(value, None | Some(UNRESOLVED))
                    || matches!(flag, "var-file" | "out" | "state" | "state-out" | "backup");
            }
            _ => {
                unsupported = true;
                break;
            }
        }
    }
    unsupported |= refresh_only && (destroy || verb == "destroy");
    CommandReview {
        danger: (verb == "destroy" || (verb == "apply" && destroy))
            .then_some(InfrastructureDestroy),
        unsupported_semantics: unsupported,
        ..CommandReview::default()
    }
}

fn infrastructure(command: &str, mut args: &[Cow<'_, str>]) -> CommandReview {
    let mut unsupported = false;
    let mut help = false;
    let mut preview = false;
    let mut destroy = false;
    while let Some((arg, rest)) = args.split_first() {
        args = rest;
        let (flag, value) = arg
            .split_once('=')
            .map_or((arg.as_ref(), None), |(f, v)| (f, Some(v)));
        match (command, flag) {
            (_, "--help" | "-h") if value.is_none() => help = true,
            (_, "destroy") if !destroy && value.is_none() => destroy = true,
            ("pulumi", "--preview-only") if destroy => match value {
                None | Some("true") => preview = true,
                Some("false") => preview = false,
                Some(_) => unsupported = true,
            },
            ("pulumi", "--yes" | "-y" | "--skip-preview" | "--non-interactive" | "--json")
            | ("cdk", "--force" | "-f" | "--all" | "--exclusively" | "-e" | "--express") => {}
            (
                "pulumi",
                "--cwd" | "-C" | "--stack" | "-s" | "--color" | "--message" | "-m" | "--parallel"
                | "-p" | "--target" | "-t",
            )
            | (
                "cdk",
                "--profile" | "--region" | "--concurrency" | "--context" | "-c" | "--app" | "-a"
                | "--output" | "-o",
            ) => {
                let value = value.or_else(|| {
                    let (word, rest) = args.split_first()?;
                    args = rest;
                    Some(word.as_ref())
                });
                unsupported |= matches!(value, None | Some(UNRESOLVED))
                    || (command == "cdk" && matches!(flag, "--app" | "-a" | "--output" | "-o"));
            }
            ("cdk", "--") if destroy => break,
            ("cdk", operand) if destroy && !operand.starts_with('-') && operand != UNRESOLVED => {}
            _ => {
                unsupported = true;
                break;
            }
        }
    }
    CommandReview {
        danger: (destroy && !help && !preview).then_some(InfrastructureDestroy),
        unsupported_semantics: unsupported || (!destroy && !help),
        ..CommandReview::default()
    }
}
