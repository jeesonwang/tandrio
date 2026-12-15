//! Auto approval evidence for a single literal invocation. This is deliberately
//! independent of read-lock eligibility: Git may refresh the worktree index.
use super::access::{Analyzer, Scope, ShellAccessKind, ShellPathExtent, Word};
use super::{has_shell_expansion, node_text, unquote_argument};
use std::path::Path;
use tree_sitter::Node;

pub(super) fn simple_invocation(command: Node<'_>, src: &str, cwd: &Path, scope: &Scope) -> bool {
    let Some(parent) = command.parent() else {
        return false;
    };
    let root = match parent.kind() {
        "program" if scope.cwd == cwd => parent,
        "list"
            if parent.child_count() == 3
                && parent.child(1).is_some_and(|op| op.kind() == "&&")
                && parent.child(2) == Some(command) =>
        {
            let Some(cd) = parent.child(0) else {
                return false;
            };
            if cd.kind() != "command"
                || cd.child_count() != 2
                || cd.child(0).is_none_or(|n| node_text(n, src) != "cd")
                || !cd.child(1).is_some_and(|n| {
                    let dir = cwd.join(unquote_argument(n, src));
                    !has_shell_expansion(n, src)
                        && dir == scope.cwd
                        && dir.starts_with(cwd)
                        && !dir
                            .components()
                            .any(|part| part == std::path::Component::ParentDir)
                })
            {
                return false;
            }
            let Some(root) = parent.parent() else {
                return false;
            };
            root
        }
        _ => return false,
    };
    root.kind() == "program"
        && root.child_count() == 1
        && !root.has_error()
        && (0..command.child_count()).all(|i| {
            matches!(
                command.field_name_for_child(i as u32),
                Some("name" | "argument")
            ) && command
                .child(i)
                .is_some_and(|n| !has_shell_expansion(n, src))
        })
}

/// Allow semantic analysis of individual literal Git queries in an AND-list
/// or pipeline, never fast-approve the entire compound command.
pub(super) fn literal_chain(command: Node<'_>, src: &str) -> bool {
    let Some(mut node) = command.parent() else {
        return false;
    };
    if !matches!(node.kind(), "list" | "pipeline") {
        return false;
    }
    if node.kind() == "list"
        && node
            .named_child(0)
            .is_some_and(|n| super::get_command_name(n, src).as_deref() == Some("cd"))
    {
        return false;
    }
    while matches!(node.kind(), "list" | "pipeline") {
        if node.kind() == "list" && node.child(1).is_none_or(|op| op.kind() != "&&") {
            return false;
        }
        let Some(parent) = node.parent() else {
            return false;
        };
        node = parent;
    }
    node.kind() == "program" && node.child_count() == 1 && !has_shell_expansion(command, src)
}

// Restrict tree enumeration to one search feeding stream filters. A second
// search or a transfer must retain its own recursive path policy.
pub(super) fn search_pipeline(command: Node<'_>, src: &str) -> bool {
    let Some(parent) = command.parent().filter(|p| p.kind() == "pipeline") else {
        return false;
    };
    parent.named_child(0) == Some(command)
        && parent
            .parent()
            .is_some_and(|root| root.kind() == "program" && root.child_count() == 1)
        && (1..parent.named_child_count()).all(|i| {
            parent.named_child(i).is_some_and(|n| {
                n.kind() == "command"
                    && matches!(
                        super::get_command_name(n, src).as_deref(),
                        Some("head" | "tail" | "wc" | "sort" | "uniq" | "cut" | "nl" | "cat")
                    )
            })
        })
}

/// Unknown executables can request review only for bounded informational
/// invocations. A leading dash alone proves nothing about an option's effects.
pub(super) fn reviewable_command(words: &[Word]) -> bool {
    let Some((cmd, args)) = words.split_first() else {
        return false;
    };
    let Some(name) = cmd.text() else {
        return false;
    };
    if !name.starts_with(|c: char| c.is_ascii_alphabetic())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return false;
    }
    match name {
        "which" | "command" => {
            let args = if name == "command" {
                match args {
                    [flag, names @ ..] if flag.text() == Some("-v") => names,
                    _ => return false,
                }
            } else {
                args
            };
            !args.is_empty()
                && args.iter().all(|w| {
                    w.text().is_some_and(|s| {
                        !s.starts_with('-')
                            && s.bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
                })
        }
        "uname" => args
            .iter()
            .all(|w| matches!(w.text(), Some("-a" | "-s" | "-m" | "-r" | "-v"))),
        "date" => {
            args.is_empty()
                || matches!(args, [fmt] if fmt.text().is_some_and(|s| s.starts_with('+')))
        }
        "whoami" | "hostname" | "id" => args.is_empty(),
        _ => matches!(args,[arg] if matches!(arg.text(),Some("--help"|"--version"))),
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct GitQuery {
    pub verb: String,
    pub operands: Vec<String>,
    pub cached: bool,
    pub names: bool,
    pub count: Option<String>,
}

fn inspection_flag(verb: &str, flag: &str) -> bool {
    match flag {
        "--short" | "-s" | "-sb" | "-bs" | "--branch" | "-b" | "--porcelain" | "--porcelain=v1"
        | "--porcelain=v2" => verb == "status",
        "--oneline" | "--decorate" | "--graph" | "--no-decorate" => matches!(verb, "log" | "show"),
        "--staged" | "--cached" => verb == "diff",
        _ if matches!(verb, "log" | "show") && flag.starts_with("--pretty=") => matches!(
            &flag["--pretty=".len()..],
            "oneline" | "short" | "medium" | "full" | "fuller"
        ),
        _ if matches!(verb, "log" | "show") && flag.starts_with("--format=") => {
            let format = &flag["--format=".len()..];
            // Named formats can be configured aliases. Signature placeholders
            // can run a verifier, including through a formatting modifier.
            format.contains('%') && !format.contains('G') && !format.contains(':')
        }
        "--stat" | "--numstat" | "--shortstat" | "--name-status" | "--name-only" | "--summary"
        | "-p" | "--patch" | "--no-patch" | "--no-color" | "--color=never" | "--no-ext-diff"
        | "--no-textconv" | "--check" | "--no-renames" | "--compact-summary" => verb != "status",
        _ => {
            let count = match verb {
                "log" => flag
                    .strip_prefix("--max-count=")
                    .or_else(|| flag.strip_prefix("-n"))
                    .or_else(|| flag.strip_prefix('-')),
                "diff" | "show" => flag
                    .strip_prefix("-U")
                    .or_else(|| flag.strip_prefix("--unified=")),
                _ => None,
            };
            count.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        }
    }
}

pub(super) fn git(a: &mut Analyzer, scope: &Scope, words: &[Word]) -> bool {
    let [exe, rest @ ..] = words else {
        return false;
    };
    if exe.text() != Some("git") {
        return false;
    }
    // Only the identity form is equivalent to our verified cwd.
    let rest = match rest {
        [flag, path, tail @ ..]
            if flag.text() == Some("-C")
                && path.text().is_some_and(|p| scope.cwd.join(p) == scope.cwd) =>
        {
            tail
        }
        _ => rest,
    };
    let mut args = rest.iter().peekable();
    while args
        .peek()
        .is_some_and(|w| matches!(w.text(), Some("--no-optional-locks" | "--no-pager")))
    {
        args.next();
    }
    let Some(
        verb @ ("diff" | "log" | "show" | "status" | "rev-parse" | "branch" | "ls-files" | "blame"),
    ) = args.next().and_then(Word::text)
    else {
        return false;
    };
    let mut query = GitQuery {
        verb: verb.into(),
        operands: Vec::new(),
        cached: false,
        names: !matches!(verb, "log" | "blame"),
        count: None,
    };
    let metadata = matches!(verb, "rev-parse" | "branch" | "ls-files");
    if metadata {
        let argv: Vec<_> = args.clone().filter_map(Word::text).collect();
        if argv.len() != args.len()
            || !match verb {
                "rev-parse" => matches!(
                    argv.as_slice(),
                    ["--show-toplevel" | "--is-inside-work-tree" | "--git-dir" | "HEAD"]
                        | ["--abbrev-ref" | "--short", "HEAD"]
                ),
                "branch" => matches!(
                    argv.as_slice(),
                    ["--show-current" | "-a" | "--all" | "-r" | "--remotes" | "--list"]
                ),
                _ => argv.is_empty() || argv == ["--cached"],
            }
        {
            return false;
        }
    }
    let mut separator = false;
    let mut paths = Vec::new();
    // Blame reads one explicit file. Keep its history semantics with
    // the reviewer and reject alternate contents, revisions or helpers.
    let mut review_options = verb == "blame";
    if verb == "blame" {
        if args.peek().is_some_and(|word| word.text() == Some("-L")) {
            args.next();
            let number = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
            if !args
                .next()
                .and_then(Word::text)
                .and_then(|s| s.split_once(','))
                .is_some_and(|(from, to)| number(from) && number(to))
            {
                return false;
            }
        }
        if args.peek().is_some_and(|word| word.text() == Some("--")) {
            args.next();
        }
        if args.len() != 1
            || args
                .peek()
                .and_then(|w| w.text())
                .is_none_or(|s| s.starts_with('-'))
        {
            return false;
        }
        separator = true;
    }
    while let Some(word) = args.next() {
        let Some(arg) = word.text() else { return false };
        if metadata {
            continue;
        }
        if !separator && arg == "--" {
            query.operands.push("--".into());
            separator = true;
            continue;
        }
        if !separator
            && verb != "status"
            && matches!(
                arg,
                "--word-diff"
                    | "--word-diff=color"
                    | "--word-diff=plain"
                    | "--color"
                    | "--color=auto"
                    | "--color=always"
                    | "--no-prefix"
                    | "--histogram"
                    | "--patience"
                    | "--minimal"
                    | "--ignore-space-change"
                    | "--ignore-all-space"
            )
        {
            review_options = true;
            continue;
        }
        if !separator && verb == "log" && matches!(arg, "-n" | "--max-count") {
            let Some(count) = args
                .next()
                .and_then(Word::text)
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            else {
                return false;
            };
            query.count = Some(count.into());
            continue;
        }
        if !separator && arg.starts_with('-') {
            if !inspection_flag(verb, arg) {
                return false;
            }
            if matches!(arg, "--cached" | "--staged") {
                query.cached = true;
            }
            if verb == "log" {
                query.names |= matches!(
                    arg,
                    "-p" | "--patch"
                        | "--stat"
                        | "--numstat"
                        | "--shortstat"
                        | "--name-status"
                        | "--name-only"
                        | "--summary"
                        | "--compact-summary"
                        | "--check"
                );
                query.count = arg
                    .strip_prefix("--max-count=")
                    .or_else(|| arg.strip_prefix("-n"))
                    .or_else(|| arg.strip_prefix('-'))
                    .filter(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
                    .map(str::to_owned)
                    .or(query.count);
            }
            continue;
        }
        let head = |s: &str| {
            s == "HEAD"
                || s.strip_prefix("HEAD~")
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        };
        if !separator && verb == "diff" && query.operands.is_empty() {
            if let Some((left, right)) = arg.split_once("..").filter(|(l, r)| head(l) && head(r)) {
                query.operands.extend([left.into(), right.into()]);
                continue;
            }
        }
        query.operands.push(arg.to_owned());
        if !separator && verb != "status" && head(arg) {
            continue;
        }
        // No Git magic pathspec, revision expressions, options with hidden
        // operands, parent traversals, stdin or filesystem comparisons.
        if arg.is_empty()
            || arg == "-"
            || arg.contains([':', '*', '?', '[', '\\', '~', '^', '@'])
            || arg.contains("..")
            || Path::new(arg).is_absolute()
        {
            return false;
        }
        paths.push(word);
    }
    // Literal operands must always participate in Deny/Ask, even if missing.
    // Revisions and paths are disambiguated by Git at the native boundary.
    if paths.is_empty() {
        a.add(
            scope,
            &Word {
                value: Some(".".into()),
                span: exe.span.clone(),
            },
            ShellAccessKind::Read,
            ShellPathExtent::Entry,
        );
    }
    for word in paths {
        a.add(scope, word, ShellAccessKind::Read, ShellPathExtent::Entry);
    }
    if a.result.git_queries.len() >= 8 {
        a.issue(super::access::ShellAnalysisIssue::AnalysisLimit);
    } else {
        a.result.git_queries.push(query);
    }
    a.result.requires_classifier |= review_options;
    a.result.git_cwd = Some(scope.cwd.clone());
    a.result.git_inspection = true;
    true
}
