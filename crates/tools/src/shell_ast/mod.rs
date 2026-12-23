pub(crate) mod access;
mod access_commands;
pub(crate) mod catastrophic;
mod dangerous;
mod git_config;
pub(crate) use git_config::inspection_paths;
mod inspection;
pub use git_config::{git_inspection_trust, verified_system_reader, InspectionTrust};
mod safety_rules;

use std::cell::RefCell;
use std::path::Path;
use std::sync::OnceLock;

use tree_sitter::{Language, Node, Parser, Tree};

use self::safety_rules::{
    classify_awk_command_safety, classify_sed_command_safety, has_shell_pattern_expansion,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellCommandSafety {
    ReadOnly,
    Write,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitConfigProbe<'a> {
    Skip,
    LocalDir {
        cwd: &'a Path,
        env: Option<Vec<(String, String)>>,
    },
    UnavailableFailClosed,
}

const READ_ONLY_ROOT_COMMANDS: &[&str] = &[
    "awk", "basename", "cat", "column", "cut", "df", "dirname", "du", "echo", "find", "git",
    "grep", "head", "less", "ls", "more", "printenv", "printf", "ps", "pwd", "rg", "ripgrep",
    "sed", "sort", "stat", "tail", "tree", "uniq", "wc", "which", "where", "whoami",
];

const WRITE_ROOT_COMMANDS: &[&str] = &[
    "chgrp", "chmod", "chown", "cp", "install", "ln", "mkdir", "mkfifo", "mknod", "mv", "rename",
    "rm", "rmdir", "shred", "touch", "truncate", "unlink",
];

const READ_ONLY_GIT_SUBCOMMANDS: &[&str] = &[
    "blame",
    "branch",
    "cat-file",
    "diff",
    "grep",
    "log",
    "ls-files",
    "remote",
    "rev-parse",
    "show",
    "describe",
];

const WRITE_GIT_SUBCOMMANDS: &[&str] = &[
    "add",
    "am",
    "checkout",
    "cherry-pick",
    "clean",
    "clone",
    "commit",
    "fetch",
    "gc",
    "init",
    "merge",
    "mv",
    "pull",
    "push",
    "rebase",
    "reset",
    "restore",
    "revert",
    "rm",
    "stash",
    "switch",
];

const WRITE_GIT_REMOTE_ACTIONS: &[&str] = &[
    "add",
    "remove",
    "rm",
    "rename",
    "set-branches",
    "set-head",
    "set-url",
    "update",
];

const UNIQ_VALUE_OPTIONS: &[&str] = &[
    "-f",
    "--skip-fields",
    "-s",
    "--skip-chars",
    "-w",
    "--check-chars",
];

const SHELL_EXPANSION_TYPES: &[&str] = &[
    "simple_expansion",
    "expansion",
    "arithmetic_expansion",
    "ansi_c_string",
    "translated_string",
    "brace_expression",
    "extglob_pattern",
];

const CHILD_STATEMENT_TYPES: &[&str] = &[
    "pipeline",
    "list",
    "subshell",
    "compound_statement",
    "negated_command",
];

static BASH_LANGUAGE: OnceLock<Language> = OnceLock::new();

thread_local! {
    static PARSER: RefCell<Option<Parser>> = const { RefCell::new(None) };
}

fn bash_language() -> Language {
    BASH_LANGUAGE
        .get_or_init(|| tree_sitter_bash::LANGUAGE.into())
        .clone()
}

fn parse_shell_tree(command: &str) -> Option<Tree> {
    PARSER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let mut parser = Parser::new();
            if parser.set_language(&bash_language()).is_err() {
                return None;
            }
            *slot = Some(parser);
        }
        let parser = slot.as_mut()?;
        let tree = parser.parse(command, None);
        if tree.is_none() {
            *slot = None;
        }
        tree
    })
}

fn node_text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

pub(crate) fn collect_descendants<'a>(
    node: Node<'a>,
    types: &[&str],
    outermost_only: bool,
) -> Vec<Node<'a>> {
    let mut result = Vec::new();
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        if types.contains(&current.kind()) {
            result.push(current);
            if outermost_only {
                continue;
            }
        }
        let child_count = current.child_count();
        for i in (0..child_count).rev() {
            if let Some(child) = current.child(i) {
                stack.push(child);
            }
        }
    }
    result
}

pub(crate) fn get_command_name(command_node: Node<'_>, source: &str) -> Option<String> {
    let name_node = command_node.child_by_field_name("name")?;
    Some(node_text(name_node, source).to_lowercase())
}

pub(crate) fn get_argument_nodes(command_node: Node<'_>) -> Vec<Node<'_>> {
    let mut args = Vec::new();
    let child_count = command_node.child_count();
    for i in 0..child_count {
        if command_node.field_name_for_child(i as u32) == Some("argument") {
            if let Some(child) = command_node.child(i) {
                args.push(child);
            }
        }
    }
    args
}

fn unquote_double_quoted(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(next @ ('$' | '`' | '"' | '\\')) => out.push(next),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn unquote_posix_word(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\n') => {}
                Some(next) => out.push(next),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn unquote_argument(node: Node<'_>, source: &str) -> String {
    let mut out = String::new();
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        match current.kind() {
            "raw_string" => {
                let text = node_text(current, source);
                out.push_str(
                    text.strip_prefix('\'')
                        .and_then(|s| s.strip_suffix('\''))
                        .unwrap_or(text),
                );
            }
            "string" => {
                let text = node_text(current, source);
                if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
                    out.push_str(&unquote_double_quoted(&text[1..text.len() - 1]));
                } else {
                    out.push_str(text);
                }
            }
            "word" | "number" => out.push_str(&unquote_posix_word(node_text(current, source))),
            "concatenation" => {
                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push(child);
                    }
                }
            }
            _ => out.push_str(node_text(current, source)),
        }
    }
    out
}

fn collect_unquoted_pattern_text(node: Node<'_>, source: &str, out: &mut String) {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        match current.kind() {
            "word" | "number" => out.push_str(node_text(current, source)),
            "raw_string" | "string" => out.push('x'),
            "concatenation" => {
                let child_count = current.child_count();
                for i in (0..child_count).rev() {
                    if let Some(child) = current.child(i) {
                        stack.push(child);
                    }
                }
            }
            _ => {}
        }
    }
}

fn has_shell_expansion(node: Node<'_>, source: &str) -> bool {
    if !collect_descendants(node, SHELL_EXPANSION_TYPES, false).is_empty() {
        return true;
    }
    match node.kind() {
        "word" => has_shell_pattern_expansion(node_text(node, source)),
        "concatenation" => {
            let mut pattern_text = String::new();
            collect_unquoted_pattern_text(node, source, &mut pattern_text);
            has_shell_pattern_expansion(&pattern_text)
        }
        _ => false,
    }
}

fn merge_safety(results: &[ShellCommandSafety]) -> ShellCommandSafety {
    if results.contains(&ShellCommandSafety::Write) {
        ShellCommandSafety::Write
    } else if results.contains(&ShellCommandSafety::Unknown) {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    }
}

fn before_terminator(args: &[String]) -> &[String] {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    &args[..end]
}

fn has_help(args: &[String], value_options: &[&str]) -> bool {
    let options = before_terminator(args);
    options.iter().enumerate().any(|(index, arg)| {
        (arg.eq_ignore_ascii_case("--help") || arg.eq_ignore_ascii_case("--version"))
            && !(index > 0 && value_options.contains(&options[index - 1].as_str()))
    })
}

fn without_option_values(args: &[String], is_value_option: impl Fn(&str) -> bool) -> Vec<String> {
    let mut result = Vec::with_capacity(args.len());
    let mut i = 0;
    while i < args.len() {
        result.push(args[i].clone());
        if is_value_option(&args[i]) {
            i += 1;
        }
        i += 1;
    }
    result
}

fn evaluate_output_option(args: &[String], long: bool, short: bool) -> Option<ShellCommandSafety> {
    for i in 0..args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if (short && arg == "-o") || (long && arg == "--output") {
            return Some(if args.get(i + 1).is_some_and(|s| !s.is_empty()) {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            });
        }
        if short && arg.starts_with("-o") && arg.len() > 2 {
            return Some(ShellCommandSafety::Write);
        }
        if long && arg.starts_with("--output=") {
            return Some(if arg.len() > 9 {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            });
        }
    }
    None
}

fn is_git_external_helper_option(arg: &str) -> bool {
    const PREFIXES: &[(&str, usize)] = &[
        ("--ext-diff", 6),
        ("--filters", 9),
        ("--show-signature", 10),
        ("--textconv", 7),
        ("--open-files-in-pager", 4),
    ];
    let name = arg.split('=').next().unwrap_or(arg);
    PREFIXES
        .iter()
        .any(|&(full, min_len)| name.len() >= min_len && full.starts_with(name))
}

fn is_git_grep_open_pager_short_flag(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('-') {
        return false;
    }
    for ch in rest.chars() {
        if ch == 'O' {
            return true;
        }
        if matches!(ch, 'e' | 'f' | 'm' | 'A' | 'B' | 'C') {
            return false;
        }
    }
    false
}

fn has_gpg_format_placeholder(arg: &str) -> bool {
    let mut rest = arg;
    while let Some(idx) = rest.find("%G") {
        let after = &rest[idx + 2..];
        if after
            .chars()
            .next()
            .is_some_and(|c| matches!(c, '?' | 'G' | 'K' | 'F' | 'P' | 'S' | 'T'))
        {
            return true;
        }
        rest = after;
    }
    false
}

fn is_git_commit_value_option(arg: &str) -> bool {
    matches!(
        arg,
        "-C" | "-c"
            | "-F"
            | "-m"
            | "-t"
            | "--author"
            | "--cleanup"
            | "--date"
            | "--file"
            | "--fixup"
            | "--message"
            | "--pathspec-from-file"
            | "--reedit-message"
            | "--reuse-message"
            | "--squash"
            | "--template"
            | "--trailer"
    )
}

fn is_write_git_branch_flag(arg: &str) -> bool {
    if arg.starts_with('-')
        && arg
            .chars()
            .nth(1)
            .is_some_and(|c| matches!(c, 'c' | 'C' | 'd' | 'D' | 'm' | 'M' | 'u' | 'U'))
    {
        return true;
    }
    const LONG_FLAGS: &[&str] = &[
        "--delete",
        "--move",
        "--copy",
        "--set-upstream",
        "--set-upstream-to",
        "--unset-upstream",
        "--create-reflog",
        "--edit-description",
    ];
    LONG_FLAGS
        .iter()
        .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
}

fn is_git_branch_list_flag(arg: &str) -> bool {
    const FLAGS: &[&str] = &[
        "-a",
        "-l",
        "-r",
        "--all",
        "--list",
        "--remotes",
        "--show-current",
        "--contains",
        "--no-contains",
        "--merged",
        "--no-merged",
        "--points-at",
    ];
    FLAGS
        .iter()
        .any(|flag| arg == *flag || arg.starts_with(&format!("{flag}=")))
}

fn evaluate_git_safety(args: &[String]) -> ShellCommandSafety {
    let Some(first) = args.first() else {
        return ShellCommandSafety::ReadOnly;
    };
    if first == "--version" {
        return ShellCommandSafety::ReadOnly;
    }
    if first == "--help" {
        return if args.len() == 1 {
            ShellCommandSafety::ReadOnly
        } else {
            ShellCommandSafety::Unknown
        };
    }
    let (no_optional_locks, effective_args) = if first == "--no-optional-locks" {
        (true, &args[1..])
    } else {
        (false, args)
    };
    let Some(sub_first) = effective_args.first() else {
        return ShellCommandSafety::Unknown;
    };
    if sub_first.starts_with('-') {
        return ShellCommandSafety::Unknown;
    }

    let subcommand = sub_first.to_lowercase();
    let rest = &effective_args[1..];
    let options = before_terminator(rest);
    let invokes_helper = options.iter().any(|arg| is_git_external_helper_option(arg))
        || (subcommand == "grep"
            && options
                .iter()
                .any(|arg| is_git_grep_open_pager_short_flag(arg)))
        || (matches!(subcommand.as_str(), "log" | "show")
            && options.iter().any(|arg| has_gpg_format_placeholder(arg)));

    if WRITE_GIT_SUBCOMMANDS.contains(&subcommand.as_str()) {
        let effective_args = if subcommand == "commit" {
            without_option_values(rest, is_git_commit_value_option)
        } else {
            rest.to_vec()
        };
        let effective_options = before_terminator(&effective_args);
        let help = has_help(&effective_args, &[]);
        let dry_run = effective_options.iter().any(|arg| arg == "--dry-run")
            || (effective_options.iter().any(|arg| arg == "-n")
                && matches!(subcommand.as_str(), "add" | "clean" | "mv" | "push" | "rm"));
        return if help || dry_run {
            ShellCommandSafety::Unknown
        } else {
            ShellCommandSafety::Write
        };
    }

    let is_safe_status = subcommand == "status" && no_optional_locks;
    if !is_safe_status && !READ_ONLY_GIT_SUBCOMMANDS.contains(&subcommand.as_str()) {
        return ShellCommandSafety::Unknown;
    }

    if matches!(subcommand.as_str(), "diff" | "log" | "show") {
        if let Some(output) = evaluate_output_option(rest, true, false) {
            return output;
        }
    }

    if subcommand == "blame"
        && before_terminator(rest)
            .iter()
            .any(|arg| arg == "--output" || arg.starts_with("--output="))
    {
        return ShellCommandSafety::Unknown;
    }

    if subcommand != "branch" && has_help(rest, &[]) {
        return ShellCommandSafety::Unknown;
    }

    if subcommand == "diff"
        && !options
            .iter()
            .any(|arg| matches!(arg.as_str(), "--cached" | "--staged" | "--no-index"))
    {
        return ShellCommandSafety::Unknown;
    }

    if subcommand == "describe"
        && options.iter().any(|arg| {
            arg == "--dirty"
                || arg.starts_with("--dirty=")
                || arg == "--broken"
                || arg.starts_with("--broken=")
        })
    {
        return ShellCommandSafety::Unknown;
    }

    if subcommand == "remote" {
        let action = rest
            .iter()
            .find(|arg| !arg.starts_with('-'))
            .map(|arg| arg.to_lowercase());
        let Some(action) = action else {
            return if invokes_helper {
                ShellCommandSafety::Unknown
            } else {
                ShellCommandSafety::ReadOnly
            };
        };
        if matches!(action.as_str(), "show" | "get-url") {
            let has_mutating_word = rest.iter().any(|arg| {
                let lower = arg.to_lowercase();
                WRITE_GIT_REMOTE_ACTIONS.contains(&lower.as_str()) || lower == "prune"
            });
            let network_show =
                action == "show" && !before_terminator(rest).iter().any(|arg| arg == "-n");
            return if has_mutating_word || invokes_helper || network_show {
                ShellCommandSafety::Unknown
            } else {
                ShellCommandSafety::ReadOnly
            };
        }
        if WRITE_GIT_REMOTE_ACTIONS.contains(&action.as_str()) {
            return ShellCommandSafety::Write;
        }
        if action == "prune" {
            return if rest.iter().any(|arg| arg == "-n" || arg == "--dry-run") {
                ShellCommandSafety::Unknown
            } else {
                ShellCommandSafety::Write
            };
        }
        return ShellCommandSafety::Unknown;
    }

    if subcommand == "branch" {
        let actions = without_option_values(rest, |arg| arg == "--format" || arg == "--sort");
        let action_options = before_terminator(&actions);
        if has_help(&actions, &[]) {
            return ShellCommandSafety::Unknown;
        }
        if actions.iter().any(|arg| is_write_git_branch_flag(arg)) {
            return if action_options
                .iter()
                .any(|arg| is_write_git_branch_flag(arg))
            {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            };
        }
        if actions.len() != rest.len() {
            return ShellCommandSafety::Unknown;
        }
        let lists = action_options
            .iter()
            .any(|arg| is_git_branch_list_flag(arg));
        if lists {
            return ShellCommandSafety::ReadOnly;
        }
        if rest.iter().any(|arg| !arg.starts_with('-')) {
            return ShellCommandSafety::Write;
        }
        if rest.iter().any(|arg| arg == "--") {
            return ShellCommandSafety::Unknown;
        }
        if invokes_helper {
            return ShellCommandSafety::Unknown;
        }
        return if rest.is_empty() {
            ShellCommandSafety::ReadOnly
        } else {
            ShellCommandSafety::Unknown
        };
    }

    if invokes_helper {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    }
}

fn is_find_value_predicate(lower: &str) -> bool {
    let Some(name) = lower.strip_prefix('-') else {
        return false;
    };
    if matches!(
        name,
        "newer"
            | "anewer"
            | "cnewer"
            | "amin"
            | "atime"
            | "cmin"
            | "ctime"
            | "mmin"
            | "mtime"
            | "context"
            | "fstype"
            | "gid"
            | "group"
            | "lname"
            | "ilname"
            | "name"
            | "iname"
            | "path"
            | "ipath"
            | "regex"
            | "iregex"
            | "inum"
            | "links"
            | "maxdepth"
            | "mindepth"
            | "perm"
            | "printf"
            | "regextype"
            | "samefile"
            | "size"
            | "type"
            | "uid"
            | "used"
            | "user"
            | "wholename"
            | "xtype"
    ) {
        return true;
    }
    name.strip_prefix("newer")
        .is_some_and(|suffix| suffix.len() == 2 && suffix.bytes().all(|b| b.is_ascii_lowercase()))
}

fn evaluate_find_safety(args: &[String]) -> ShellCommandSafety {
    let mut result = ShellCommandSafety::ReadOnly;
    let mut i = 0;
    while i < args.len() {
        let lower = args[i].to_lowercase();
        if lower == "--" {
            return merge_safety(&[result, ShellCommandSafety::Unknown]);
        }
        if lower == "--help" || lower == "--version" {
            return ShellCommandSafety::Unknown;
        }
        if is_find_value_predicate(&lower) {
            i += 1;
            if args
                .get(i)
                .is_none_or(|next| next.chars().next().is_none_or(|c| c == '-'))
            {
                result = merge_safety(&[result, ShellCommandSafety::Unknown]);
            }
            i += 1;
            continue;
        }
        if lower == "-delete" {
            result = ShellCommandSafety::Write;
            i += 1;
            continue;
        }
        if lower.starts_with("-fls") || lower.starts_with("-fprint") {
            result = ShellCommandSafety::Write;
            i += if lower.starts_with("-fprintf") { 3 } else { 2 };
            continue;
        }
        if matches!(lower.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir") {
            let Some(invoked) = args.get(i + 1).map(|s| s.to_lowercase()) else {
                return merge_safety(&[result, ShellCommandSafety::Unknown]);
            };
            let rest_start = i + 2;
            let end = (rest_start..args.len())
                .find(|&index| matches!(args[index].as_str(), ";" | "\\;" | "+"));
            let invoked_args = args
                .get(rest_start..end.unwrap_or(args.len()))
                .unwrap_or(&[]);
            let mut nested = ShellCommandSafety::Unknown;
            if WRITE_ROOT_COMMANDS.contains(&invoked.as_str()) {
                nested = if has_help(invoked_args, &[]) {
                    ShellCommandSafety::Unknown
                } else {
                    ShellCommandSafety::Write
                };
            } else if matches!(invoked.as_str(), "kill" | "killall" | "pkill") {
                nested = process_safety(&invoked, invoked_args);
            }
            result = merge_safety(&[result, nested]);
            i = end.map_or(args.len(), |e| e + 1);
            continue;
        }
        i += 1;
    }
    result
}

fn evaluate_uniq_safety(args: &[String]) -> ShellCommandSafety {
    let mut positional = 0usize;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            return if args.len() - i + positional > 2 {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::ReadOnly
            };
        } else if UNIQ_VALUE_OPTIONS.contains(&arg) {
            i += 1;
            if args.get(i).is_none_or(|s| s.is_empty()) {
                return ShellCommandSafety::Unknown;
            }
        } else if arg == "-" || !arg.starts_with('-') {
            positional += 1;
        }
        i += 1;
    }
    if positional >= 2 {
        ShellCommandSafety::Write
    } else {
        ShellCommandSafety::ReadOnly
    }
}

fn is_signal_zero(s: &str) -> bool {
    let rest = if s
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sig"))
    {
        &s[3..]
    } else {
        s
    };
    !rest.is_empty() && rest.bytes().all(|b| b == b'0')
}

fn is_kill_list_or_zero_flag(arg: &str) -> bool {
    let Some(rest) = arg.strip_prefix('-') else {
        return false;
    };
    if let Some(long) = rest.strip_prefix('-') {
        let flag_name = long.split_once('=').map_or(long, |(name, _)| name);
        flag_name == "table" || flag_name.ends_with("list")
    } else {
        rest.starts_with(['l', 'L', '0'])
    }
}

fn process_safety(root: &str, args: &[String]) -> ShellCommandSafety {
    let options = before_terminator(args);
    let mut signal_value_options = vec!["--signal"];
    if root != "pkill" {
        signal_value_options.push("-s");
    }
    if root == "kill" {
        signal_value_options.push("-n");
    }

    if args.is_empty()
        || has_help(args, &[])
        || options
            .iter()
            .any(|arg| matches!(arg.as_str(), "-h" | "-V" | "-help" | "-version"))
    {
        return ShellCommandSafety::Unknown;
    }

    for (index, arg) in options.iter().enumerate() {
        let prev_is_signal_opt =
            index > 0 && signal_value_options.contains(&options[index - 1].as_str());
        let has_meta = arg
            .chars()
            .any(|c| matches!(c, '$' | '`' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}'));
        if (has_meta && (arg.starts_with('-') || prev_is_signal_opt))
            || is_kill_list_or_zero_flag(arg)
            || arg.strip_prefix("--signal=").is_some_and(is_signal_zero)
            || arg.strip_prefix('-').is_some_and(is_signal_zero)
            || (root == "kill"
                && (arg.strip_prefix("-s").is_some_and(is_signal_zero)
                    || arg.strip_prefix("-n").is_some_and(is_signal_zero)))
            || (root == "killall" && arg.strip_prefix("-s").is_some_and(is_signal_zero))
            || (prev_is_signal_opt && is_signal_zero(arg))
        {
            return ShellCommandSafety::Unknown;
        }
    }

    ShellCommandSafety::Write
}

fn is_unsafe_rg_arg(arg: &str) -> bool {
    arg == "--hostname-bin"
        || arg.starts_with("--hostname-bin=")
        || arg == "--pre"
        || arg.starts_with("--pre=")
        || arg == "--search-zip"
        || arg
            .strip_prefix('-')
            .is_some_and(|rest| rest.find('z').is_some_and(|pos| !rest[..pos].contains('-')))
}

fn has_mutating_shell_expansion(node: Node<'_>) -> bool {
    for desc in collect_descendants(node, &["arithmetic_expansion", "expansion"], false) {
        if desc.kind() == "arithmetic_expansion" {
            return true;
        }
        let mut cursor = desc.walk();
        let children: Vec<_> = desc.children(&mut cursor).collect();
        for pair in children.windows(2) {
            if pair[0].kind() == "@" && pair[1].kind() == "P" {
                return true;
            }
        }
        for child in children {
            let kind = child.kind();
            if kind == "subscript" || (!child.is_named() && matches!(kind, "=" | ":=")) {
                return true;
            }
        }
    }
    false
}

fn collect_substitutions<'a>(node: Node<'a>, worklist: &mut Vec<Node<'a>>) -> ShellCommandSafety {
    let mut result = if has_mutating_shell_expansion(node) {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    };
    let substitutions = collect_descendants(
        node,
        &["command_substitution", "process_substitution"],
        true,
    );
    if !substitutions.is_empty() {
        result = ShellCommandSafety::Unknown;
        for substitution in substitutions {
            let mut cursor = substitution.walk();
            for child in substitution.named_children(&mut cursor) {
                worklist.push(child);
            }
        }
    }
    result
}

fn printf_format_uses_n_specifier(format: &str) -> bool {
    let bytes = format.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if i >= bytes.len() {
            break;
        }
        if bytes[i] == b'%' {
            i += 1;
            continue;
        }
        while i < bytes.len()
            && matches!(
                bytes[i],
                b'0'..=b'9'
                    | b'-'
                    | b'+'
                    | b' '
                    | b'#'
                    | b'\''
                    | b'*'
                    | b'.'
                    | b'$'
                    | b'h'
                    | b'l'
                    | b'j'
                    | b't'
                    | b'z'
                    | b'L'
                    | b'q'
            )
        {
            i += 1;
        }
        if i < bytes.len() && matches!(bytes[i], b'n' | b'N') {
            return true;
        }
        if i < bytes.len() {
            i += 1;
        }
    }
    false
}

fn evaluate_printf_safety(args: &[String]) -> ShellCommandSafety {
    let Some(first) = args.first() else {
        return ShellCommandSafety::ReadOnly;
    };
    let format = if first == "--" {
        args.get(1)
    } else if first.starts_with('-') {
        return ShellCommandSafety::Unknown;
    } else {
        Some(first)
    };
    if format.is_some_and(|fmt| printf_format_uses_n_specifier(fmt)) {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    }
}

fn evaluate_command_direct<'a>(
    command_node: Node<'a>,
    source: &str,
    worklist: &mut Vec<Node<'a>>,
) -> ShellCommandSafety {
    let name_node = command_node.child_by_field_name("name");
    let raw_root = name_node.map(|n| node_text(n, source));
    let root = name_node.map(|n| node_text(n, source).to_lowercase());
    let arg_nodes = get_argument_nodes(command_node);
    let args: Vec<String> = arg_nodes
        .iter()
        .map(|node| unquote_argument(*node, source))
        .collect();

    let mut result = match (name_node, raw_root, root.as_deref()) {
        (None, _, _) | (_, None, _) | (_, _, None) => ShellCommandSafety::ReadOnly,
        (Some(cmd_name_node), Some(raw), Some(root_str))
            if raw != root_str
                || raw.contains(['\'', '"', '\\', '$', '`'])
                || cmd_name_node.named_child_count() != 1
                || cmd_name_node
                    .named_child(0)
                    .is_none_or(|c| c.kind() != "word") =>
        {
            ShellCommandSafety::Unknown
        }
        (_, _, Some(root_str)) if WRITE_ROOT_COMMANDS.contains(&root_str) => {
            if has_help(&args, &[]) {
                ShellCommandSafety::Unknown
            } else {
                ShellCommandSafety::Write
            }
        }
        (_, _, Some(root_str @ ("kill" | "killall" | "pkill"))) => process_safety(root_str, &args),
        (_, _, Some("git")) => evaluate_git_safety(&args),
        (_, _, Some("find")) => evaluate_find_safety(&args),
        (_, _, Some("sed")) => classify_sed_command_safety(&args),
        (_, _, Some("awk")) => classify_awk_command_safety(&args),
        (_, _, Some(root_str @ ("sort" | "tree"))) => {
            let mut r = evaluate_output_option(&args, root_str == "sort", true)
                .unwrap_or(ShellCommandSafety::ReadOnly);
            if has_help(&args, &["-o", "--output"]) {
                r = ShellCommandSafety::Unknown;
            }
            if before_terminator(&args).iter().any(|arg| {
                arg.starts_with("--o")
                    || arg.strip_prefix('-').is_some_and(|rest| {
                        rest.find('o')
                            .is_some_and(|pos| pos > 0 && !rest[..pos].contains('-'))
                    })
                    || (root_str == "sort" && arg.starts_with("--co"))
            }) {
                r = merge_safety(&[r, ShellCommandSafety::Unknown]);
            }
            r
        }
        (_, _, Some("uniq")) => {
            if has_help(&args, &[]) {
                ShellCommandSafety::Unknown
            } else {
                evaluate_uniq_safety(&args)
            }
        }
        (_, _, Some("tee")) => {
            let writes_file = args.iter().enumerate().any(|(index, arg)| {
                !arg.starts_with('-') || (index > 0 && args[index - 1] == "--")
            });
            if writes_file {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            }
        }
        (_, _, Some("dd")) => {
            if args.iter().any(|arg| arg.starts_with("of=")) {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            }
        }
        (_, _, Some("printf")) => evaluate_printf_safety(&args),
        (_, _, Some("less" | "more")) => ShellCommandSafety::Unknown,
        (_, _, Some("rg" | "ripgrep"))
            if before_terminator(&args)
                .iter()
                .any(|arg| is_unsafe_rg_arg(arg)) =>
        {
            ShellCommandSafety::Unknown
        }
        (_, _, Some(root_str)) => {
            if READ_ONLY_ROOT_COMMANDS.contains(&root_str) {
                ShellCommandSafety::ReadOnly
            } else {
                ShellCommandSafety::Unknown
            }
        }
    };

    if result == ShellCommandSafety::ReadOnly
        && root.as_deref().is_some_and(|r| {
            matches!(
                r,
                "awk"
                    | "find"
                    | "git"
                    | "printf"
                    | "rg"
                    | "ripgrep"
                    | "sed"
                    | "sort"
                    | "tree"
                    | "uniq"
            )
        })
        && arg_nodes
            .iter()
            .any(|node| has_shell_expansion(*node, source))
    {
        result = ShellCommandSafety::Unknown;
    }

    if result == ShellCommandSafety::Write
        && !root
            .as_deref()
            .is_some_and(|r| matches!(r, "find" | "git" | "sed" | "sort" | "tree"))
        && has_help(&args, &[])
    {
        result = ShellCommandSafety::Unknown;
    }

    let mut cursor = command_node.walk();
    let has_environment = command_node
        .named_children(&mut cursor)
        .any(|child| child.kind() == "variable_assignment");
    if root.is_some() && has_environment {
        result = merge_safety(&[result, ShellCommandSafety::Unknown]);
    }

    let mut all = vec![
        result,
        evaluate_redirection_safety(command_node, source, worklist),
    ];
    let mut sub_cursor = command_node.walk();
    for child in command_node.named_children(&mut sub_cursor) {
        if !child.kind().ends_with("_redirect") {
            all.push(collect_substitutions(child, worklist));
        }
    }
    merge_safety(&all)
}

fn evaluate_redirection_safety<'a>(
    node: Node<'a>,
    source: &str,
    worklist: &mut Vec<Node<'a>>,
) -> ShellCommandSafety {
    let mut result = ShellCommandSafety::ReadOnly;
    let mut cursor = node.walk();
    for redirect in node.named_children(&mut cursor) {
        if !redirect.kind().ends_with("_redirect") {
            continue;
        }
        result = merge_safety(&[result, collect_substitutions(redirect, worklist)]);
        if redirect.kind() != "file_redirect" {
            continue;
        }
        let mut op_cursor = redirect.walk();
        let operator = redirect
            .children(&mut op_cursor)
            .find(|child| child.kind() != "file_descriptor");
        let Some(op) = operator else {
            return ShellCommandSafety::Unknown;
        };
        match op.kind() {
            "<" | "<&" => {}
            "<&-" | ">&-" => {
                if redirect.child_by_field_name("destination").is_some() {
                    return ShellCommandSafety::Unknown;
                }
            }
            ">" | ">>" | "&>" | "&>>" | ">|" => return ShellCommandSafety::Write,
            ">&" => {
                let Some(destination) = redirect.child_by_field_name("destination") else {
                    return ShellCommandSafety::Unknown;
                };
                let target = unquote_argument(destination, source);
                if target == "-"
                    || (!target.is_empty() && target.bytes().all(|b| b.is_ascii_digit()))
                {
                    continue;
                }
                let has_meta = target.chars().any(|c| {
                    matches!(c, '$' | '`' | '*' | '?' | '(' | ')' | '[' | ']' | '{' | '}')
                });
                result = merge_safety(&[
                    result,
                    if has_meta {
                        ShellCommandSafety::Unknown
                    } else {
                        ShellCommandSafety::Write
                    },
                ]);
            }
            _ => return ShellCommandSafety::Unknown,
        }
    }
    result
}

fn evaluate_root_safety(root: Node<'_>, source: &str) -> (bool, ShellCommandSafety) {
    let mut has_non_comment = false;
    let mut acc = ShellCommandSafety::ReadOnly;
    let mut worklist = Vec::new();
    let mut cursor = root.walk();
    for child in root.named_children(&mut cursor) {
        if child.kind() != "comment" {
            has_non_comment = true;
        }
        worklist.push(child);
    }
    while let Some(node) = worklist.pop() {
        let step = match node.kind() {
            "command" => evaluate_command_direct(node, source, &mut worklist),
            "comment" => ShellCommandSafety::ReadOnly,
            kind if CHILD_STATEMENT_TYPES.contains(&kind) => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    worklist.push(child);
                }
                ShellCommandSafety::ReadOnly
            }
            "redirected_statement" => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    if !child.kind().ends_with("_redirect") {
                        worklist.push(child);
                    }
                }
                evaluate_redirection_safety(node, source, &mut worklist)
            }
            "variable_assignment" | "variable_assignments" => merge_safety(&[
                ShellCommandSafety::Unknown,
                collect_substitutions(node, &mut worklist),
            ]),
            "function_definition" => ShellCommandSafety::Unknown,
            _ => {
                let mut c = node.walk();
                for child in node.named_children(&mut c) {
                    worklist.push(child);
                }
                ShellCommandSafety::Unknown
            }
        };
        acc = merge_safety(&[acc, step]);
    }
    (has_non_comment, acc)
}

fn classify_internal(
    command: &str,
    git_probe: GitConfigProbe<'_>,
    allow_continuation_recheck: bool,
) -> ShellCommandSafety {
    if command.trim().is_empty() {
        return ShellCommandSafety::Unknown;
    }

    let Some(tree) = parse_shell_tree(command) else {
        return ShellCommandSafety::Unknown;
    };
    classify_parsed(
        tree.root_node(),
        command,
        git_probe,
        allow_continuation_recheck,
    )
}

fn classify_parsed(
    root: Node<'_>,
    command: &str,
    git_probe: GitConfigProbe<'_>,
    allow_continuation_recheck: bool,
) -> ShellCommandSafety {
    if root.named_child_count() == 0 || root.has_error() {
        return ShellCommandSafety::Unknown;
    }

    let (has_non_comment, mut safety) = evaluate_root_safety(root, command);
    if !has_non_comment {
        return ShellCommandSafety::Unknown;
    }
    if allow_continuation_recheck
        && safety == ShellCommandSafety::ReadOnly
        && command.contains("\\\n")
    {
        let normalized = command.replace("\\\n", "");
        if classify_internal(&normalized, GitConfigProbe::Skip, false)
            != ShellCommandSafety::ReadOnly
        {
            return ShellCommandSafety::Unknown;
        }
    }

    if safety == ShellCommandSafety::ReadOnly
        && git_config::local_git_config_makes_command_unsafe(root, command, git_probe)
    {
        safety = ShellCommandSafety::Unknown;
    }
    safety
}

pub fn classify_shell_command_safety(command: &str) -> ShellCommandSafety {
    classify_internal(command, GitConfigProbe::Skip, true)
}

pub fn classify_shell_command_safety_with_probe(
    command: &str,
    git_probe: GitConfigProbe<'_>,
) -> ShellCommandSafety {
    classify_internal(command, git_probe, true)
}

pub fn is_shell_command_read_only_ast(command: &str, git_probe: GitConfigProbe<'_>) -> bool {
    classify_internal(command, git_probe, true) == ShellCommandSafety::ReadOnly
}
