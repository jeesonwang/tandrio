//! Operand roles for decoded argv. Unknown words keep their positions.
use regex::Regex;
use std::borrow::Cow;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

use super::access::{
    Analyzer, DangerousShellOperation, Scope,
    ShellAccessKind::{self, Edit, Read},
    ShellAnalysisIssue::{DynamicPath, TargetProofUnavailable, UnknownCommand, UnsupportedOptions},
    ShellDeferredWrite,
    ShellDestinationMode::{self, Directory, Exact, Infer},
    ShellPathExtent::{self, Entry, Tree},
    ShellTransferKind, Word,
};
use super::catastrophic::Effect;
use super::dangerous::{classify_command, UNRESOLVED};

#[derive(Clone, Copy)]
enum OptionRole {
    LineLength,
    Parents,
    Flag,
    ReviewFlag,
    Glob,
    Files,
    Recursive,
    FollowTreeLinks,
    Symbolic,
    InPlace,
    Exact,
    Directory,
    IgnoreValue,
    ReadFile,
    ScriptFile,
    WriteFile,
    Expression,
}

fn option_role(name: &str, flag: &str) -> Option<OptionRole> {
    use OptionRole::*;
    Some(match (name, flag) {
        (
            "cat",
            "-b" | "-e" | "-n" | "-s" | "-t" | "-u" | "-v" | "-A" | "-E" | "-T" | "--number"
            | "--number-nonblank" | "--show-all" | "--show-tabs" | "--show-ends"
            | "--show-nonprinting" | "--squeeze-blank",
        ) => Flag,
        ("head" | "tail", "-n" | "-c" | "--lines" | "--bytes") => IgnoreValue,
        ("head" | "tail", "-q" | "-v") => Flag,
        ("nl", "-b" | "-n" | "-s" | "-w" | "-v" | "-i") => IgnoreValue,
        ("cut", "-b" | "-c" | "-d" | "-f") => IgnoreValue,
        ("cut", "-s")
        | ("file", "-b" | "-i" | "-L")
        | ("df" | "du", "-h" | "-k" | "-m")
        | ("du", "-s") => Flag,
        ("wc", "-c" | "-m" | "-l" | "-L" | "-w") => Flag,
        (
            "grep" | "rg",
            "-A" | "-B" | "-C" | "-m" | "--after-context" | "--before-context" | "--context"
            | "--max-count",
        ) => IgnoreValue,
        ("rg", "-g" | "--glob") => Glob,
        ("rg", "--files") => Files,
        (
            "rg",
            "-t" | "-T" | "--type" | "--type-not" | "-j" | "--threads" | "-M" | "--max-columns"
            | "--max-depth" | "--max-filesize" | "--sort" | "--sortr",
        ) => IgnoreValue,
        ("rg", "--hidden" | "--no-ignore" | "-u" | "--unrestricted") => Flag,
        (
            "rg",
            "-S"
            | "-s"
            | "--smart-case"
            | "--case-sensitive"
            | "--column"
            | "--no-heading"
            | "--heading"
            | "--no-line-number"
            | "--no-messages"
            | "--files-with-matches"
            | "--count"
            | "--count-matches",
        ) => ReviewFlag,
        (
            "rg" | "grep",
            "--ignore-case" | "--fixed-strings" | "--word-regexp" | "--line-regexp"
            | "--invert-match" | "--only-matching",
        ) => ReviewFlag,
        ("grep" | "rg", "-e" | "--regexp") => Expression,
        ("grep" | "rg", "-f" | "--file") => ReadFile,
        ("grep", "-r" | "--recursive") => Recursive,
        ("grep", "-R" | "--dereference-recursive") | ("rg", "-L" | "--follow") => FollowTreeLinks,
        (
            "grep" | "rg",
            "-i" | "-n" | "-v" | "-w" | "-x" | "-F" | "-l" | "-c" | "-q" | "-H" | "-h" | "-o",
        ) => Flag,
        ("grep", "-E" | "-G") => Flag,
        // The lower-case spelling has historically also meant -RL on BSD.
        ("cp", "-r") => FollowTreeLinks,
        ("cp", "-R" | "-a" | "--archive" | "--recursive") => Recursive,
        ("mv" | "cp" | "install" | "ln", "-T" | "--no-target-directory") => Exact,
        ("mv" | "cp" | "install" | "ln", "-t" | "--target-directory") => Directory,
        ("cp" | "mv", "-i" | "-n" | "-f" | "-v") => Flag,
        ("install", "-m" | "--mode" | "-g" | "-o") => IgnoreValue,
        ("ln", "-s" | "--symbolic") => Symbolic,
        ("ln", "-f" | "-n" | "-v") => Flag,
        ("rm", "-r" | "-R" | "--recursive") => Recursive,
        ("rm", "-f" | "-i" | "-v" | "-d" | "--force") => Flag,
        ("mkdir", "-p" | "--parents") => Parents,
        ("mkdir", "-m" | "--mode") => IgnoreValue,
        ("touch", "-a" | "-m" | "-c" | "-h") => Flag,
        ("touch", "-d" | "-t" | "--date") => IgnoreValue,
        ("touch" | "truncate", "-r" | "--reference") => ReadFile,
        ("truncate" | "shred", "-s" | "--size")
        | ("shred", "-n" | "--iterations" | "--random-source") => IgnoreValue,
        ("tee", "-a" | "-i" | "--append" | "--ignore-interrupts") => Flag,
        ("sort", "-o" | "--output") => WriteFile,
        ("sort", "-r" | "-n" | "-u" | "-b" | "-f" | "-h") => Flag,
        ("uniq", "-c" | "-d" | "-u" | "-i") => Flag,
        ("uniq", "-f" | "-s" | "-w" | "--skip-fields" | "--skip-chars" | "--check-chars") => {
            IgnoreValue
        }
        ("sed", "-e" | "--expression") => Expression,
        ("sed", "-f" | "--file") => ScriptFile,
        ("sed", "-i" | "--in-place") => InPlace,
        ("sed", "-l" | "--line-length") => LineLength,
        ("sed", "-n" | "-E" | "-r" | "-u" | "-z") => Flag,
        ("awk", "-f") => ScriptFile,
        ("awk", "-F" | "-v") => IgnoreValue,
        _ => return None,
    })
}

#[derive(Clone)]
struct Operands {
    parents: bool,
    short_in_place_without_suffix: bool,
    bsd_line_buffering: bool,
    backup_suffix: Option<Word>,
    positional: Vec<Word>,
    scripts: Vec<Word>,
    target: Option<Word>,
    mode: ShellDestinationMode,
    recursive: bool,
    symbolic: bool,
    in_place: bool,
    explicit_program: bool,
}

fn parse(a: &mut Analyzer, name: &str, args: &[Word], scope: &Scope, bsd_sed: bool) -> Operands {
    let mut out = Operands {
        parents: false,
        short_in_place_without_suffix: false,
        bsd_line_buffering: false,
        backup_suffix: None,
        positional: vec![],
        scripts: vec![],
        target: None,
        mode: Infer,
        recursive: false,
        symbolic: false,
        in_place: false,
        explicit_program: false,
    };
    let mut i = 0;
    let mut options = true;
    let mut unrestricted = 0u8;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        let Some(s) = arg.text() else {
            out.positional.push(arg.clone());
            continue;
        };
        if options && s == "--" {
            options = false;
            continue;
        }
        if !options || !s.starts_with('-') || s == "-" {
            out.positional.push(arg.clone());
            continue;
        }
        if matches!(name, "head" | "tail")
            && s.strip_prefix('-')
                .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        {
            continue;
        }
        let long = s.starts_with("--");
        let mut rest = &s[1..];
        while !rest.is_empty() {
            let (key, attached);
            let short;
            if long {
                let (flag, v) = s.split_once('=').map_or((s, None), |(f, v)| (f, Some(v)));
                key = flag;
                attached = v;
                rest = "";
            } else {
                let ch = rest.chars().next().expect("nonempty option suffix");
                short = format!("-{ch}");
                key = &short;
                rest = &rest[ch.len_utf8()..];
                attached = None;
            }
            let Some(role) = option_role(name, key) else {
                // Display-only variants have no additional path operands. Keep
                // checking every file against policy and require model review.
                if matches!(name, "rg" | "grep")
                    && matches!(
                        s,
                        "--color=auto"
                            | "--color=never"
                            | "--color=always"
                            | "--line-number"
                            | "--with-filename"
                            | "--no-filename"
                    )
                {
                    a.result.requires_classifier = true;
                    break;
                }
                // Unknown reader flags are for the reviewer. Never infer
                // the target of a transfer, edit, script or launcher this way.
                if matches!(
                    name,
                    "cat"
                        | "head"
                        | "tail"
                        | "wc"
                        | "nl"
                        | "cut"
                        | "file"
                        | "df"
                        | "du"
                        | "grep"
                        | "rg"
                ) && !matches!(
                    key,
                    "--pre"
                        | "--pre-glob"
                        | "--ignore-file"
                        | "--config"
                        | "--files-from"
                        | "--dereference-recursive"
                ) {
                    if a.model_gap(UnsupportedOptions) {
                        // An unknown search flag may re-include ignored files.
                        if name == "rg" {
                            a.result.search_no_ignore = true;
                            a.result.search_hidden = true;
                        }
                        review_option_value(a, scope, arg);
                    }
                } else {
                    a.issue(UnsupportedOptions);
                }
                // Keep the next literal as a candidate: an unknown flag may take no value.
                break;
            };
            if name == "rg" {
                match key {
                    "--hidden" => a.result.search_hidden = true,
                    "--no-ignore" => a.result.search_no_ignore = true,
                    "-u" | "--unrestricted" => {
                        unrestricted = unrestricted.saturating_add(1);
                        a.result.search_no_ignore = true;
                        a.result.search_hidden |= unrestricted >= 2;
                    }
                    _ => {}
                }
                a.result.requires_classifier |= a.result.search_no_ignore || a.result.search_hidden;
            }
            if matches!(role, OptionRole::LineLength)
                && key == "-l"
                && (rest.is_empty() || !rest.starts_with(|c: char| c.is_ascii_digit()))
            {
                out.bsd_line_buffering = true;
                if bsd_sed {
                    continue;
                }
            }
            match role {
                OptionRole::Files
                | OptionRole::Flag
                | OptionRole::ReviewFlag
                | OptionRole::Parents
                | OptionRole::Recursive
                | OptionRole::FollowTreeLinks
                | OptionRole::Symbolic
                | OptionRole::InPlace
                | OptionRole::Exact => {
                    if matches!(role, OptionRole::Files) {
                        out.explicit_program = true;
                    }
                    if attached.is_some() && !matches!(role, OptionRole::InPlace) {
                        a.issue(UnsupportedOptions);
                    }
                    match role {
                        OptionRole::ReviewFlag => a.result.requires_classifier = true,
                        OptionRole::Recursive => out.recursive = true,
                        OptionRole::FollowTreeLinks => {
                            out.recursive = true;
                            // A descendant link can cross the verified tree root.
                            a.issue(TargetProofUnavailable);
                        }
                        OptionRole::Parents => out.parents = true,
                        OptionRole::Symbolic => out.symbolic = true,
                        OptionRole::Exact => {
                            if out.mode != Infer {
                                a.issue(UnsupportedOptions);
                            }
                            out.mode = Exact;
                        }
                        OptionRole::InPlace => {
                            out.in_place = true;
                            if let Some(suffix) =
                                attached.or_else(|| (!rest.is_empty()).then_some(rest))
                            {
                                out.backup_suffix = Some(Word {
                                    value: Some(suffix.into()),
                                    span: arg.span.clone(),
                                });
                            } else if key == "-i" {
                                out.short_in_place_without_suffix = true;
                                if bsd_sed {
                                    out.backup_suffix = args.get(i).cloned();
                                    if out.backup_suffix.is_some() {
                                        i += 1;
                                    } else {
                                        a.issue(UnsupportedOptions);
                                    }
                                }
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                _ => {
                    let val = if let Some(value) =
                        attached.or_else(|| (!rest.is_empty()).then_some(rest))
                    {
                        Word {
                            value: Some(value.to_owned()),
                            span: arg.span.clone(),
                        }
                    } else if let Some(w) = args.get(i) {
                        i += 1;
                        w.clone()
                    } else {
                        a.issue(UnsupportedOptions);
                        break;
                    };
                    match role {
                        OptionRole::LineLength => {
                            if !val.text().is_some_and(|s| {
                                !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
                            }) {
                                a.issue(UnsupportedOptions);
                            }
                        }
                        OptionRole::Directory => {
                            if out.mode != Infer {
                                a.issue(UnsupportedOptions);
                            }
                            out.target = Some(val);
                            out.mode = Directory;
                        }
                        OptionRole::Glob => {
                            // Explicit globs can re-include ignored and hidden files.
                            a.result.search_no_ignore = true;
                            a.result.search_hidden = true;
                            a.result.requires_classifier = true;
                        }
                        OptionRole::Expression => {
                            out.explicit_program = true;
                            out.scripts.push(val);
                        }
                        OptionRole::ScriptFile => {
                            out.explicit_program = true;
                            a.add(scope, &val, Read, Entry);
                            a.issue(UnknownCommand);
                        }
                        OptionRole::ReadFile => {
                            a.add(scope, &val, Read, Entry);
                            if matches!(name, "grep" | "rg") {
                                out.explicit_program = true;
                            }
                        }
                        OptionRole::WriteFile => {
                            a.add(scope, &val, Edit, Entry);
                        }
                        _ => {}
                    }
                    break;
                }
            }
        }
    }
    out
}

fn stream_path(a: &mut Analyzer, scope: &Scope, w: &Word, k: ShellAccessKind, e: ShellPathExtent) {
    if w.text() != Some("-") {
        a.add(scope, w, k, e);
    }
}

// The model judges semantics, not workspace boundaries. Bind literal
// operands (including --flag=value) to file policy before requesting review.
// A candidate is not proof of read-only execution.
fn review_option_value(a: &mut Analyzer, scope: &Scope, word: &Word) {
    let Some(raw) = word.text() else { return };
    let value = match raw.split_once('=') {
        Some((_, value)) => value,
        None if raw.contains('/') => {
            a.issue(TargetProofUnavailable);
            return;
        }
        None => return,
    };
    if !value.is_empty() {
        a.add(
            scope,
            &Word {
                value: Some(value.to_owned()),
                span: word.span.clone(),
            },
            Read,
            Entry,
        );
    }
}

fn unmodeled_command(
    a: &mut Analyzer,
    name: &str,
    args: &[Word],
    scope: &Scope,
    span: &Range<usize>,
) {
    if !a.model_gap(UnknownCommand) {
        return;
    }
    if name.contains('/') {
        a.add(
            scope,
            &Word {
                value: Some(name.to_owned()),
                span: span.clone(),
            },
            Read,
            Entry,
        );
    }
    // No reliable input/output roles: check both policies, including on
    // option values. After --, even a leading dash belongs to the path.
    let mut options = true;
    let first = a.result.files.len();
    for arg in args {
        if options && arg.text() == Some("--") {
            options = false;
        } else if options && arg.text().is_some_and(|s| s.starts_with('-')) {
            review_option_value(a, scope, arg);
        } else if arg.text() != Some("") {
            a.add(scope, arg, Read, Entry);
        }
    }
    for index in first..a.result.files.len() {
        a.result.possible_edits.insert(index);
        a.mutate(index);
    }
}

fn safe_printf_format(format: &str) -> bool {
    let mut chars = format.chars();
    while let Some(c) = chars.next() {
        if c == '%' && !matches!(chars.next(), Some('%' | 's' | 'b' | 'q')) {
            return false;
        }
    }
    true
}

pub(super) fn leaf(
    a: &mut Analyzer,
    name: &str,
    args: &[Word],
    scope: &Scope,
    span: &Range<usize>,
) {
    match name {
        "echo" | ":" | "true" | "false" | "pwd" => return,
        "unlink" | "shred" | "truncate" if a.deny_only => {
            let effect = if name == "unlink" {
                Effect::Remove
            } else {
                Effect::Write
            };
            for w in parse(a, name, args, scope, false).positional {
                a.add_effect(scope, &w, Edit, Entry, effect);
            }
            return;
        }
        "ls" => {
            let mut flags = true;
            let mut explicit = false;
            for arg in args {
                match arg.text() {
                    Some("--") if flags => flags = false,
                    Some(flag) if flags && flag.starts_with('-') => {
                        if !flag[1..].chars().all(|ch| "laAhFtSr1d".contains(ch))
                            && a.model_gap(UnsupportedOptions)
                        {
                            review_option_value(a, scope, arg);
                        }
                    }
                    _ => {
                        a.add(scope, arg, Read, Entry);
                        explicit = true;
                    }
                }
            }
            if !explicit {
                a.add(
                    scope,
                    &Word {
                        value: Some(".".into()),
                        span: span.clone(),
                    },
                    Read,
                    Entry,
                );
            }
            return;
        }
        "find" => {
            let (roots, predicates) = args.split_at(
                args.iter()
                    .position(|word| word.text().is_some_and(|s| s.starts_with('-') || s == "("))
                    .unwrap_or(args.len()),
            );
            for root in roots {
                a.add(scope, root, Read, Entry);
            }
            if roots.is_empty() {
                a.add(
                    scope,
                    &Word {
                        value: Some(".".into()),
                        span: span.clone(),
                    },
                    Read,
                    Entry,
                );
            }
            let mut rest = predicates.iter();
            let mut descendants_only = false;
            let mut names = Vec::new();
            while let Some(opt) = rest.next() {
                match opt.text() {
                    Some(flag @ ("-name" | "-iname" | "-type" | "-maxdepth" | "-mindepth")) => {
                        let Some(value) = rest.next().and_then(Word::text) else {
                            a.issue(UnsupportedOptions);
                            break;
                        };
                        if a.deny_only {
                            match flag {
                                "-type" if value == "f" => descendants_only = true,
                                "-mindepth" if value.parse::<usize>().is_ok_and(|n| n > 0) => {
                                    descendants_only = true
                                }
                                "-name" | "-iname" if !value.contains(['\0', '[', '{', '\\']) => {
                                    if let Ok(glob) = globset::GlobBuilder::new(value)
                                        .case_insensitive(flag == "-iname")
                                        .build()
                                    {
                                        names.push(glob.compile_matcher());
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some("-print" | "-print0") => {}
                    Some("-delete") => {
                        a.issue(UnsupportedOptions);
                        a.needs_expansion = true;
                        if a.deny_only {
                            for root in roots {
                                let excluded = root
                                    .text()
                                    .and_then(|s| Path::new(s).file_name())
                                    .is_some_and(|base| names.iter().any(|g| !g.is_match(base)));
                                let effect = if descendants_only || excluded {
                                    Effect::RemoveDescendants
                                } else {
                                    Effect::Remove
                                };
                                a.add_effect(scope, root, Edit, Tree, effect);
                            }
                        }
                    }
                    _ => {
                        a.issue(UnsupportedOptions);
                        break;
                    }
                }
            }
            a.result.requires_classifier = true;
            return;
        }
        "rustfmt" => {
            let check = args.first().and_then(Word::text) == Some("--check");
            let paths = &args[usize::from(check)..];
            if paths.is_empty()
                || !paths.iter().all(|w| {
                    w.text()
                        .is_some_and(|s| !s.starts_with('-') && s.ends_with(".rs"))
                })
            {
                unmodeled_command(a, name, args, scope, span);
                return;
            }
            for path in paths {
                a.add(scope, path, Read, Entry);
                if !check {
                    if let Some(idx) = a.add(scope, path, Edit, Entry) {
                        a.mutate(idx);
                    }
                }
            }
            a.result.requires_classifier = true;
            return;
        }
        "git" if matches!(args, [arg] if arg.text() == Some("--version")) => {
            a.result.requires_classifier = true;
            return;
        }
        "cargo" | "go" | "npm" | "pnpm" | "yarn" | "uv" | "python" | "python3" if matches!(args,[arg] if matches!(arg.text(),Some("--version"|"--help"))) =>
        {
            a.result.requires_classifier = true;
            return;
        }
        "git" | "terraform" | "pulumi" | "cdk" | "cargo" | "go" | "npm" | "pnpm" | "yarn"
        | "pytest" | "python" | "python3" | "uv" => {
            let argv: Vec<_> = std::iter::once(Cow::Borrowed(name))
                .chain(
                    args.iter()
                        .map(|word| Cow::Borrowed(word.text().unwrap_or(UNRESOLVED))),
                )
                .collect();
            let review = classify_command(&argv);
            if let Some(kind) = review.danger {
                let end = args.last().map_or(span.end, |w| span.end.max(w.span.end));
                a.result.dangerous.push(DangerousShellOperation {
                    kind,
                    source: span.start..end,
                });
            }
            a.result.requires_classifier |= review.routine_build;
            if review.unsupported_semantics {
                match name {
                    // Ambiguous destructive options or an explicit launcher
                    // cannot be cleared by a model verdict.
                    "git" | "terraform" | "pulumi" | "cdk" => a.issue(UnsupportedOptions),
                    "go" if args.first().is_some_and(|arg| {
                        matches!(arg.text(), Some("build" | "vet" | "test"))
                    }) =>
                    {
                        a.issue(UnknownCommand)
                    }
                    _ => unmodeled_command(a, name, args, scope, span),
                }
            }
            return;
        }
        "printf" => {
            let format = args.first().and_then(Word::text).unwrap_or_default();
            // Numeric conversions in shell builtins can invoke arithmetic evaluation.
            if format.starts_with('-') || !safe_printf_format(format) {
                a.issue(UnknownCommand);
            }
            return;
        }
        "test" => {
            match args {
                [] | [_] => {}
                [flag, w]
                    if matches!(
                        flag.text(),
                        Some("-e" | "-f" | "-d" | "-r" | "-w" | "-x" | "-s" | "-L" | "-h")
                    ) =>
                {
                    a.add(scope, w, Read, Entry);
                }
                [flag, _] if matches!(flag.text(), Some("-n" | "-z" | "!")) => {}
                [_, op, _] if matches!(op.text(), Some("=" | "!=")) => {}
                [left, op, right]
                    if matches!(
                        op.text(),
                        Some("-eq" | "-ne" | "-lt" | "-gt" | "-le" | "-ge")
                    ) && [left, right]
                        .iter()
                        .all(|w| w.text().is_some_and(|s| s.parse::<i64>().is_ok())) => {}
                _ => a.issue(UnsupportedOptions),
            }
            return;
        }
        "dd" => {
            for w in args {
                if let Some((k, v)) = w.text().and_then(|s| s.split_once('=')) {
                    match k {
                        "if" | "of" => {
                            a.add(
                                scope,
                                &Word {
                                    value: Some(v.to_owned()),
                                    span: w.span.clone(),
                                },
                                if k == "if" { Read } else { Edit },
                                Entry,
                            );
                        }
                        "bs" | "ibs" | "obs" | "count" | "seek" | "skip" | "status" => {}
                        _ => a.issue(UnsupportedOptions),
                    }
                } else {
                    a.issue(UnsupportedOptions);
                }
            }
            return;
        }
        "nl" | "cut" | "file" | "df" | "du" => a.result.requires_classifier = true,
        "cat" | "head" | "tail" | "wc" | "grep" | "rg" | "sort" | "uniq" | "sed" | "awk" | "cp"
        | "mv" | "install" | "ln" | "mkdir" | "rmdir" | "rm" | "touch" | "tee" => {}
        _ => {
            if a.reviewable_leaf.as_ref() == Some(span) {
                a.result.requires_classifier = true;
            } else {
                unmodeled_command(a, name, args, scope, span);
            }
            return;
        }
    }
    a.result.uses_rg |= name == "rg";
    let op = parse(a, name, args, scope, false);
    match name {
        "cat" | "head" | "tail" | "wc" | "sort" | "nl" | "cut" | "file" | "df" | "du" => {
            for w in &op.positional {
                stream_path(a, scope, w, Read, Entry);
            }
        }
        "grep" | "rg" => {
            let skip = usize::from(!op.explicit_program);
            let extent = if name == "rg" || op.recursive {
                Tree
            } else {
                Entry
            };
            let mut inputs = op.positional.iter().skip(skip).peekable();
            if inputs.peek().is_none() && extent == Tree {
                a.add(
                    scope,
                    &Word {
                        value: Some(".".into()),
                        span: span.clone(),
                    },
                    Read,
                    Tree,
                );
            }
            for w in inputs {
                stream_path(a, scope, w, Read, extent);
            }
        }
        "cp" | "mv" | "install" | "ln" => transfer(a, name, op, scope, span),
        "rm" | "mkdir" | "rmdir" | "touch" | "tee" => {
            let mut changed = Vec::new();
            for w in &op.positional {
                if op.parents {
                    mkdir_parents(a, scope, w, &mut changed);
                    continue;
                }
                let effect = match name {
                    "rm" | "rmdir" => Effect::Remove,
                    "tee" => Effect::Write,
                    _ => Effect::Metadata,
                };
                if let Some(idx) = a.add_effect(
                    scope,
                    w,
                    Edit,
                    if op.recursive { Tree } else { Entry },
                    effect,
                ) {
                    changed.push(idx);
                }
            }
            if matches!(name, "rm" | "mkdir" | "rmdir" | "touch") {
                for idx in changed {
                    a.mutate(idx);
                }
            }
        }
        "uniq" => {
            for (idx, w) in op.positional.iter().enumerate() {
                match idx {
                    0 => stream_path(a, scope, w, Read, Entry),
                    1 => {
                        a.add(scope, w, Edit, Entry);
                    }
                    _ => a.issue(UnsupportedOptions),
                }
            }
        }
        "sed" | "awk" => {
            let different_suffix = op.short_in_place_without_suffix;
            let include_bsd = name == "sed" && (different_suffix || op.bsd_line_buffering);
            let mut changes = editor(a, name, op, scope);
            if include_bsd && a.reserve() {
                // BSD consumes the next argument to -i and treats -l as line buffering.
                if different_suffix {
                    a.issue(UnsupportedOptions);
                }
                let bsd = parse(a, name, args, scope, true);
                // A standalone numeric address without a command is an invalid sed program.
                // In particular, BSD cannot execute the GNU "-l 80 'script' input" form.
                let address_only = !bsd.explicit_program
                    && bsd
                        .positional
                        .first()
                        .and_then(Word::text)
                        .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()));
                if !address_only {
                    changes.extend(editor(a, name, bsd, scope));
                }
            }
            for i in changes {
                a.mutate(i);
            }
        }
        _ => {}
    }
}

fn mkdir_parents(a: &mut Analyzer, scope: &Scope, word: &Word, changes: &mut Vec<usize>) {
    let Some(value) = word.text() else {
        a.issue(DynamicPath);
        return;
    };
    let mut prefix = PathBuf::new();
    for component in Path::new(value).components() {
        prefix.push(component);
        if matches!(component, Component::Normal(_)) {
            let prefix_word = Word {
                value: prefix.to_str().map(str::to_owned),
                span: word.span.clone(),
            };
            let start = a.result.files.len();
            let complete = a
                .add_effect(scope, &prefix_word, Edit, Entry, Effect::Metadata)
                .is_some();
            for i in start..a.result.files.len() {
                a.result.files[i].create_if_missing = true;
                changes.push(i);
            }
            if !complete {
                break;
            }
        }
    }
}

fn backup_edits(
    a: &mut Analyzer,
    scope: &Scope,
    input: &Word,
    suffix: &Word,
    changes: &mut Vec<usize>,
) {
    let (Some(path), Some(ext)) = (input.text(), suffix.text()) else {
        a.issue(DynamicPath);
        return;
    };
    if ext.is_empty() {
        return;
    }
    let mut names = vec![format!("{path}{ext}")];
    if ext.contains('*') {
        if ext.matches('*').count().saturating_mul(path.len()) > 65536 {
            a.issue(super::access::ShellAnalysisIssue::AnalysisLimit);
        } else {
            names.push(ext.replace('*', path));
        }
    }
    for name in names {
        if let Some(i) = a.add(
            scope,
            &Word {
                value: Some(name),
                span: input.span.clone(),
            },
            Edit,
            Entry,
        ) {
            changes.push(i);
        }
    }
}

fn editor(a: &mut Analyzer, name: &str, mut op: Operands, scope: &Scope) -> Vec<usize> {
    if !op.explicit_program && !op.positional.is_empty() {
        op.scripts.push(op.positional.remove(0));
    }
    for script in &op.scripts {
        if let Some(program) = script.text() {
            if name == "sed" {
                sed_program(a, scope, program, script);
            } else {
                awk_program(a, scope, program, script);
            }
        } else {
            a.issue(DynamicPath);
        }
    }
    let mut mutations = vec![];
    for w in &op.positional {
        if name == "awk"
            && w.text()
                .is_some_and(|s| s.split_once('=').is_some_and(|(k, _)| !k.contains('/')))
        {
            a.issue(UnsupportedOptions);
            continue;
        }
        stream_path(a, scope, w, Read, Entry);
        if op.in_place {
            if let Some(backup) = &op.backup_suffix {
                backup_edits(a, scope, w, backup, &mut mutations);
            }
            if let Some(idx) = a.add(scope, w, Edit, Entry) {
                mutations.push(idx);
            }
        }
    }
    mutations
}

fn transfer(a: &mut Analyzer, name: &str, mut op: Operands, scope: &Scope, span: &Range<usize>) {
    // With one operand ln creates the source basename in the current directory.
    if name == "ln" && op.mode == Infer && op.positional.len() == 1 {
        op.mode = Exact;
        let source = &op.positional[0];
        op.target = Some(Word {
            value: source
                .text()
                .and_then(|s| std::path::Path::new(s).file_name())
                .and_then(|s| s.to_str())
                .map(str::to_owned),
            span: source.span.clone(),
        });
    }

    let mut primary = scope.clone();
    let alternate = primary.alternate_cwd.take();
    let mut changes = Vec::new();
    if let Some(other) = alternate {
        if other != primary.cwd
            && op
                .positional
                .iter()
                .chain(op.target.iter())
                .any(|w| w.text().is_some_and(|s| Path::new(s).is_relative()))
        {
            a.issue(super::access::ShellAnalysisIssue::UnknownCwd);
            if a.reserve() {
                let mut alt = primary.clone();
                alt.cwd = other;
                transfer_in_cwd(a, name, op.clone(), &alt, span, &mut changes);
            }
        }
    }
    transfer_in_cwd(a, name, op, &primary, span, &mut changes);
    for i in changes {
        a.mutate(i);
    }
}

fn transfer_in_cwd(
    a: &mut Analyzer,
    name: &str,
    mut op: Operands,
    scope: &Scope,
    span: &Range<usize>,
    changes: &mut Vec<usize>,
) {
    let target = op.target.take().or_else(|| op.positional.pop());
    let Some(target) = target else {
        a.issue(UnsupportedOptions);
        return;
    };
    if op.positional.is_empty() || (op.mode == Exact && op.positional.len() != 1) {
        a.issue(UnsupportedOptions);
    }
    let mut sources = vec![];
    let extent = if op.recursive || name == "mv" {
        Tree
    } else {
        Entry
    };
    for w in &op.positional {
        if name != "ln" || !op.symbolic {
            if let Some(idx) = a.add(scope, w, Read, extent) {
                sources.push(idx);
            }
        }
        if name == "mv" {
            if let Some(idx) = a.add_effect(scope, w, Edit, extent, Effect::Remove) {
                changes.push(idx);
            }
        }
    }
    let effect = if op.mode == Exact {
        Effect::Write
    } else {
        Effect::Destination
    };
    if let Some(id) = a.add_effect(scope, &target, Edit, Entry, effect) {
        let dest = a.result.files[id].path.clone();
        if name == "ln" {
            if op.mode != Exact {
                // ln may append the basename to an existing directory. Both paths must reach policy.
                a.issue(TargetProofUnavailable);
                for w in &op.positional {
                    if let Some(base) = w.text().and_then(|s| std::path::Path::new(s).file_name()) {
                        let linked = Word {
                            value: dest.join(base).to_str().map(str::to_owned),
                            span: target.span.clone(),
                        };
                        if let Some(idx) = a.add(scope, &linked, Edit, Entry) {
                            changes.push(idx);
                        }
                    }
                }
            }
        } else if a.reserve() {
            a.result.deferred_writes.push(ShellDeferredWrite {
                kind: match name {
                    "cp" => ShellTransferKind::Copy,
                    "mv" => ShellTransferKind::Move,
                    _ => ShellTransferKind::Install,
                },
                source_accesses: sources,
                destination: dest,
                destination_access: id,
                mode: op.mode,
                source: span.clone(),
                identity_invalidated: a.result.files[id].identity_invalidated,
            });
        }
        changes.push(id);
    }
}

fn script_path(a: &mut Analyzer, scope: &Scope, w: &Word, file: &str, kind: ShellAccessKind) {
    if file.is_empty() {
        a.issue(UnsupportedOptions);
        return;
    }
    a.add(
        scope,
        &Word {
            value: Some(file.to_owned()),
            span: w.span.clone(),
        },
        kind,
        Entry,
    );
}

fn sed_program(a: &mut Analyzer, scope: &Scope, program: &str, w: &Word) {
    use super::safety_rules::{
        classify_sed_script_safety, parse_sed_address, scan_delimited_section,
    };
    for mut line in program.lines() {
        while !line.is_empty() {
            let command = &line[parse_sed_address(line, 0)..];
            let Some(op) = command.chars().next() else {
                break;
            };
            if matches!(op, 'r' | 'R' | 'w' | 'W') {
                script_path(
                    a,
                    scope,
                    w,
                    command[1..].trim_start(),
                    if matches!(op, 'r' | 'R') { Read } else { Edit },
                );
                break;
            }
            let after = if op == 's' {
                let Some(delim) = command[1..].chars().next() else {
                    a.issue(UnknownCommand);
                    break;
                };
                let Some(flags) = scan_delimited_section(command, 1 + delim.len_utf8(), delim)
                    .and_then(|i| scan_delimited_section(command, i, delim))
                else {
                    a.issue(UnknownCommand);
                    break;
                };
                let options = &command[flags..];
                let end = options.find(';').unwrap_or(options.len());
                if let Some(write) = options[..end].find('w') {
                    if !options[..write]
                        .chars()
                        .all(|c| c.is_ascii_digit() || matches!(c, 'g' | 'I' | 'p' | 'M' | ' '))
                    {
                        a.issue(UnknownCommand);
                    }
                    script_path(a, scope, w, options[write + 1..].trim_start(), Edit);
                    break;
                }
                &command[flags + end..]
            } else {
                &command[command.find(';').unwrap_or(command.len())..]
            };
            let script = &line[..line.len() - after.len()];
            if classify_sed_script_safety(script) != super::ShellCommandSafety::ReadOnly {
                a.issue(UnknownCommand);
            }
            let Some(rest) = after.strip_prefix(';') else {
                break;
            };
            line = rest;
        }
    }
}

fn awk_program(a: &mut Analyzer, scope: &Scope, program: &str, w: &Word) {
    // A full AWK program can replace ARGV, load code or run child programs. Accept
    // only a literal print form, while keeping static writes from opaque programs.
    static SIMPLE: OnceLock<Regex> = OnceLock::new();
    static PRINT: OnceLock<Regex> = OnceLock::new();
    let statement = r#"print(?:\s+(?:\$[0-9]+|[0-9]+|"[^"\\]*"))?\s*(?:>>?\s*"([^"\\]+)")?"#;
    let simple = SIMPLE.get_or_init(|| {
        Regex::new(&format!(
            r"^\s*(?:BEGIN\s*|END\s*)?\{{\s*{statement}\s*;?\s*\}}\s*$"
        ))
        .expect("valid literal awk program")
    });
    let print = PRINT.get_or_init(|| {
        Regex::new(&format!(r"^\s*{statement}\s*$")).expect("valid literal awk print")
    });
    if !simple.is_match(program) {
        a.issue(UnknownCommand);
    }
    for fragment in super::safety_rules::split_awk_statements(program).statements {
        if let Some(file) = print.captures(fragment).and_then(|cap| cap.get(1)) {
            script_path(a, scope, w, file.as_str(), Edit);
            if file.as_str().starts_with("/dev/") {
                a.issue(UnsupportedOptions);
            }
        }
    }
}
