use std::sync::OnceLock;

use regex::Regex;

use super::ShellCommandSafety;

const SED_VALUE_OPTIONS: &[&str] = &["-f", "--file", "-e", "--expression", "-l", "--line-length"];

fn awk_unknown_operation_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:system|close)\s*\(|getline\b").expect("valid awk regex"))
}

fn awk_print_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:print|printf)\b").expect("valid awk print regex"))
}

fn has_unbackslashed_ewr_space(s: &str) -> bool {
    let mut prev: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if matches!(ch, 'e' | 'w' | 'r')
            && prev != Some('\\')
            && chars.peek().is_some_and(|next| next.is_whitespace())
        {
            return true;
        }
        prev = Some(ch);
    }
    false
}

fn skip_whitespace(s: &str, mut pos: usize) -> usize {
    while let Some(ch) = s[pos..].chars().next() {
        if !ch.is_whitespace() {
            break;
        }
        pos += ch.len_utf8();
    }
    pos
}

fn parse_sed_single_address(s: &str, start: usize) -> Option<usize> {
    let first = s[start..].chars().next()?;
    if first.is_ascii_digit() {
        let mut pos = start;
        while let Some(ch) = s[pos..].chars().next() {
            if !ch.is_ascii_digit() {
                break;
            }
            pos += ch.len_utf8();
        }
        Some(pos)
    } else if first == '$' {
        Some(start + 1)
    } else {
        None
    }
}

/// Parses `\s*(?:(?:\d+|\$)(?:\s*,\s*(?:\d+|\$))?|\/(?:\\[\s\S]|[^/\\])*\/)?\s*`
/// from `start`, returning the byte offset of the sed command character.
pub(super) fn parse_sed_address(script: &str, start: usize) -> usize {
    let mut pos = skip_whitespace(script, start);
    if let Some(after_first) = parse_sed_single_address(script, pos) {
        pos = after_first;
        let after_comma_ws = skip_whitespace(script, pos);
        if script[after_comma_ws..].starts_with(',') {
            let after_second_ws = skip_whitespace(script, after_comma_ws + 1);
            if let Some(after_second) = parse_sed_single_address(script, after_second_ws) {
                pos = after_second;
            }
        }
    } else if script[pos..].starts_with('/') {
        if let Some(after_regex) = scan_delimited_section(script, pos + 1, '/') {
            pos = after_regex;
        }
    }
    skip_whitespace(script, pos)
}

pub(super) fn scan_delimited_section(script: &str, start: usize, delimiter: char) -> Option<usize> {
    let mut escaped = false;
    for (rel_idx, ch) in script[start..].char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == delimiter {
            return Some(start + rel_idx + ch.len_utf8());
        }
    }
    None
}

fn is_safe_sed_command_char(ch: char) -> bool {
    matches!(
        ch,
        'd' | 'D'
            | 'g'
            | 'G'
            | 'h'
            | 'H'
            | 'l'
            | 'n'
            | 'N'
            | 'p'
            | 'P'
            | 'q'
            | 'Q'
            | 'x'
            | 'z'
            | '='
    )
}

fn classify_single_sed_command_safety(script: &str) -> ShellCommandSafety {
    let compatibility_unknown = has_unbackslashed_ewr_space(script);
    let command_offset = parse_sed_address(script, 0);
    if command_offset == script.len() {
        return ShellCommandSafety::ReadOnly;
    }

    let command = script[command_offset..]
        .chars()
        .next()
        .expect("checked non-empty slice");
    let after_command_offset = command_offset + command.len_utf8();

    if command == 'w' || command == 'W' {
        return if !script[after_command_offset..].trim().is_empty() {
            ShellCommandSafety::Write
        } else {
            ShellCommandSafety::Unknown
        };
    }
    if matches!(command, 'e' | 'E' | 'r' | 'R') {
        return ShellCommandSafety::Unknown;
    }

    if command == 's' {
        let Some(delimiter) = script[after_command_offset..].chars().next() else {
            return ShellCommandSafety::Unknown;
        };
        if delimiter == '\\' || delimiter.is_whitespace() {
            return ShellCommandSafety::Unknown;
        }
        let pattern_start = after_command_offset + delimiter.len_utf8();
        let Some(replacement_start) = scan_delimited_section(script, pattern_start, delimiter)
        else {
            return ShellCommandSafety::Unknown;
        };
        let Some(flags_start) = scan_delimited_section(script, replacement_start, delimiter) else {
            return ShellCommandSafety::Unknown;
        };

        let flags = script[flags_start..].trim();
        if flags.chars().any(|c| matches!(c, ';' | '\n' | '{' | '}')) {
            return ShellCommandSafety::Unknown;
        }
        if let Some(write_flag) = flags.find('w') {
            return if !flags[write_flag + 1..].trim().is_empty() {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            };
        }
        if flags
            .chars()
            .any(|c| matches!(c, 'e' | 'E' | 'r' | 'R' | 'w' | 'W'))
        {
            return ShellCommandSafety::Unknown;
        }
        if !flags
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, 'g' | 'I' | 'p' | 'M'))
        {
            return ShellCommandSafety::Unknown;
        }
        return if compatibility_unknown {
            ShellCommandSafety::Unknown
        } else {
            ShellCommandSafety::ReadOnly
        };
    }

    if script[after_command_offset..]
        .chars()
        .any(|c| matches!(c, ';' | '\n' | '{' | '}'))
    {
        return ShellCommandSafety::Unknown;
    }
    if !is_safe_sed_command_char(command) {
        return ShellCommandSafety::Unknown;
    }
    if compatibility_unknown {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    }
}

fn next_sed_separator(script: &str, start: usize) -> usize {
    for (rel_idx, ch) in script[start..].char_indices() {
        if ch == ';' || ch == '\n' {
            return start + rel_idx;
        }
    }
    script.len()
}

pub(crate) fn classify_sed_script_safety(script: &str) -> ShellCommandSafety {
    let mut result = ShellCommandSafety::ReadOnly;
    let mut start = 0;
    while start < script.len() {
        let command_offset = parse_sed_address(script, start);
        if command_offset == script.len() {
            return result;
        }
        let command = script[command_offset..]
            .chars()
            .next()
            .expect("checked non-empty slice");
        let after_command_offset = command_offset + command.len_utf8();

        if command == 'w' || command == 'W' {
            let writer = classify_single_sed_command_safety(&script[start..]);
            return if writer == ShellCommandSafety::Write {
                ShellCommandSafety::Write
            } else {
                ShellCommandSafety::Unknown
            };
        }
        if matches!(command, 'e' | 'E' | 'r' | 'R') {
            return ShellCommandSafety::Unknown;
        }
        if command != 's' && !is_safe_sed_command_char(command) {
            return ShellCommandSafety::Unknown;
        }

        let separator = if command == 's' {
            let Some(delimiter) = script[after_command_offset..].chars().next() else {
                return ShellCommandSafety::Unknown;
            };
            if delimiter == '\\' || delimiter.is_whitespace() {
                return ShellCommandSafety::Unknown;
            }
            let pattern_start = after_command_offset + delimiter.len_utf8();
            let Some(replacement_start) = scan_delimited_section(script, pattern_start, delimiter)
            else {
                return ShellCommandSafety::Unknown;
            };
            let Some(flags_start) = scan_delimited_section(script, replacement_start, delimiter)
            else {
                return ShellCommandSafety::Unknown;
            };
            next_sed_separator(script, flags_start)
        } else {
            next_sed_separator(script, after_command_offset)
        };

        let current = classify_single_sed_command_safety(&script[start..separator]);
        if current == ShellCommandSafety::Write {
            return ShellCommandSafety::Write;
        }
        if current == ShellCommandSafety::Unknown {
            result = ShellCommandSafety::Unknown;
        }
        if separator == script.len() {
            return result;
        }
        start = separator + 1;
    }
    result
}

const SHORT_SED_BUNDLE_FLAGS: &[char] = &['n', 'E', 'r', 's', 'u', 'z'];

fn trim_sed_bundle_prefix(arg: &str) -> Option<&str> {
    arg.strip_prefix('-')
        .map(|rest| rest.trim_start_matches(SHORT_SED_BUNDLE_FLAGS))
}

fn is_short_sed_e_bundle(arg: &str) -> bool {
    trim_sed_bundle_prefix(arg)
        .and_then(|rest| rest.strip_prefix('e'))
        .is_some_and(|tail| !tail.is_empty())
}

fn is_sed_in_place_flag(arg: &str) -> bool {
    if arg == "--in-place" || arg.starts_with("--in-place=") {
        return true;
    }
    trim_sed_bundle_prefix(arg).is_some_and(|rest| rest.starts_with(['i', 'I']))
}

fn is_safe_sed_option(arg: &str) -> bool {
    if matches!(arg, "--quiet" | "--silent" | "--line-length") || arg.starts_with("--line-length=")
    {
        return true;
    }
    matches!(arg, "-n" | "-E" | "-l" | "-r" | "-s" | "-u" | "-z")
}

pub(crate) fn classify_sed_command_safety(args: &[String]) -> ShellCommandSafety {
    let terminator = args.iter().position(|a| a == "--");
    let options = &args[..terminator.unwrap_or(args.len())];
    if options.iter().enumerate().any(|(index, arg)| {
        (arg.eq_ignore_ascii_case("--help") || arg.eq_ignore_ascii_case("--version"))
            && !(index > 0 && SED_VALUE_OPTIONS.contains(&options[index - 1].as_str()))
    }) {
        return ShellCommandSafety::Unknown;
    }

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            break;
        }
        if SED_VALUE_OPTIONS.contains(&arg) {
            i += 2;
            continue;
        }
        if is_short_sed_e_bundle(arg) {
            i += 1;
            continue;
        }
        if is_sed_in_place_flag(arg) {
            return ShellCommandSafety::Write;
        }
        i += 1;
    }

    let mut scripts: Vec<&str> = Vec::new();
    let mut script_arguments = vec![false; args.len()];
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            if scripts.is_empty() {
                let Some(script) = args.get(i + 1) else {
                    return ShellCommandSafety::Unknown;
                };
                if script.starts_with('-') {
                    return ShellCommandSafety::Unknown;
                }
                scripts.push(script.as_str());
                script_arguments[i + 1] = true;
            }
            break;
        }
        if arg == "-l" || arg == "--line-length" {
            i += 1;
            if args.get(i).is_none_or(|s| s.is_empty()) {
                return ShellCommandSafety::Unknown;
            }
            i += 1;
            continue;
        }
        if arg.starts_with("-f") || arg == "--file" || arg.starts_with("--file=") {
            return ShellCommandSafety::Unknown;
        }
        if arg == "-e" || arg == "--expression" {
            i += 1;
            let Some(script) = args.get(i).filter(|s| !s.is_empty()) else {
                return ShellCommandSafety::Unknown;
            };
            if script.starts_with('-') {
                return ShellCommandSafety::Unknown;
            }
            scripts.push(script.as_str());
            script_arguments[i] = true;
        } else if let Some(script) = arg
            .strip_prefix("-e")
            .filter(|s| !s.is_empty())
            .or_else(|| arg.strip_prefix("--expression="))
        {
            if script.starts_with('-') {
                return ShellCommandSafety::Unknown;
            }
            scripts.push(script);
            script_arguments[i] = true;
        } else if arg.starts_with('-') && !is_safe_sed_option(arg) {
            return ShellCommandSafety::Unknown;
        } else if !arg.starts_with('-') && scripts.is_empty() {
            scripts.push(arg);
            script_arguments[i] = true;
        }
        i += 1;
    }

    let mut result = ShellCommandSafety::ReadOnly;
    for script in scripts {
        match classify_sed_script_safety(script) {
            ShellCommandSafety::Write => return ShellCommandSafety::Write,
            ShellCommandSafety::Unknown => result = ShellCommandSafety::Unknown,
            ShellCommandSafety::ReadOnly => {}
        }
    }

    let remaining_joined = args
        .iter()
        .enumerate()
        .filter(|(index, _)| !script_arguments[*index])
        .map(|(_, s)| s.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if has_unbackslashed_ewr_space(&remaining_joined) {
        ShellCommandSafety::Unknown
    } else {
        result
    }
}

pub(super) struct SplitAwkResult<'a> {
    pub(super) statements: Vec<&'a str>,
    ambiguous_slash: bool,
    unsupported_at: bool,
}

pub(super) fn split_awk_statements(script: &str) -> SplitAwkResult<'_> {
    let mut statements = Vec::new();
    let mut ambiguous_slash = false;
    let mut unsupported_at = false;
    let mut start = 0usize;
    let mut escaped = false;
    let mut in_string = false;
    let mut in_regex = false;
    let mut previous_significant: Option<char> = None;

    let mut pos = 0usize;
    while pos < script.len() {
        let ch = script[pos..]
            .chars()
            .next()
            .expect("checked pos < script.len()");
        let next_pos = pos + ch.len_utf8();

        if escaped {
            escaped = false;
            pos = next_pos;
            continue;
        }
        if (in_string || in_regex) && ch == '\\' {
            escaped = true;
            pos = next_pos;
            continue;
        }
        if in_string {
            if ch == '"' {
                in_string = false;
            }
            pos = next_pos;
            continue;
        }
        if in_regex {
            if ch == '/' {
                in_regex = false;
            }
            pos = next_pos;
            continue;
        }
        if ch == '"' {
            in_string = true;
            pos = next_pos;
            continue;
        }
        if ch == '/' && previous_significant.is_none_or(|p| "({[=,:;!~?&|".contains(p)) {
            in_regex = true;
            pos = next_pos;
            continue;
        }
        if ch == '/' {
            ambiguous_slash = true;
        }
        if ch == '@' {
            unsupported_at = true;
        }
        if ch == '#' {
            statements.push(&script[start..pos]);
            match script[next_pos..].find('\n') {
                Some(rel_newline) => {
                    let newline = next_pos + rel_newline;
                    start = newline + 1;
                    pos = newline + 1;
                    previous_significant = Some('\n');
                    continue;
                }
                None => {
                    return SplitAwkResult {
                        statements,
                        ambiguous_slash,
                        unsupported_at,
                    };
                }
            }
        }
        if matches!(ch, ';' | '{' | '}' | '\n') {
            statements.push(&script[start..pos]);
            start = next_pos;
            previous_significant = Some(ch);
            pos = next_pos;
            continue;
        }
        if !ch.is_whitespace() {
            previous_significant = Some(ch);
        }
        pos = next_pos;
    }

    statements.push(&script[start..]);
    SplitAwkResult {
        statements,
        ambiguous_slash,
        unsupported_at,
    }
}

/// Non-lookaround linear match for:
/// `^\s*(?:print|printf)\b(?!\s*\()(?:(?:"(?:\\[\s\S]|[^"\\])*")|[^">|])*>>?\s*"[^"]*"\s*$`
fn is_awk_static_write(stmt: &str) -> bool {
    let trimmed = stmt.trim_start();
    let after_kw = if let Some(rest) = trimmed.strip_prefix("printf") {
        rest
    } else if let Some(rest) = trimmed.strip_prefix("print") {
        rest
    } else {
        return false;
    };

    if after_kw
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return false;
    }
    if after_kw.trim_start().starts_with('(') {
        return false;
    }

    let mut pos = 0usize;
    while pos < after_kw.len() {
        let ch = after_kw[pos..]
            .chars()
            .next()
            .expect("checked pos < after_kw.len()");
        if ch == '"' {
            pos += 1;
            let mut closed = false;
            while pos < after_kw.len() {
                let inner_ch = after_kw[pos..]
                    .chars()
                    .next()
                    .expect("checked pos < after_kw.len()");
                pos += inner_ch.len_utf8();
                if inner_ch == '\\' {
                    let Some(escaped_ch) = after_kw[pos..].chars().next() else {
                        return false;
                    };
                    pos += escaped_ch.len_utf8();
                } else if inner_ch == '"' {
                    closed = true;
                    break;
                }
            }
            if !closed {
                return false;
            }
        } else if ch == '>' {
            break;
        } else if ch == '|' {
            return false;
        } else {
            pos += ch.len_utf8();
        }
    }

    let rest = &after_kw[pos..];
    let after_redir = if let Some(r) = rest.strip_prefix(">>") {
        r
    } else if let Some(r) = rest.strip_prefix('>') {
        r
    } else {
        return false;
    };

    let Some(after_open_quote) = after_redir.trim_start().strip_prefix('"') else {
        return false;
    };
    let Some(end_quote) = after_open_quote.find('"') else {
        return false;
    };
    after_open_quote[end_quote + 1..].trim().is_empty()
}

pub(crate) fn classify_awk_script_safety(script: &str) -> ShellCommandSafety {
    let split = split_awk_statements(script);
    if !split.ambiguous_slash
        && split
            .statements
            .iter()
            .any(|stmt| is_awk_static_write(stmt))
    {
        return ShellCommandSafety::Write;
    }
    if split.unsupported_at || awk_unknown_operation_regex().is_match(script) {
        return ShellCommandSafety::Unknown;
    }
    if awk_print_regex().is_match(script) && script.contains(['>', '|']) {
        ShellCommandSafety::Unknown
    } else {
        ShellCommandSafety::ReadOnly
    }
}

pub(crate) fn classify_awk_command_safety(args: &[String]) -> ShellCommandSafety {
    let mut program_index: Option<usize> = None;
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--" {
            program_index = Some(i + 1);
            break;
        }
        if arg == "-F" || arg == "-v" {
            i += 1;
            if args.get(i).is_none_or(|s| s.is_empty()) {
                return ShellCommandSafety::Unknown;
            }
            i += 1;
            continue;
        }
        if (arg.starts_with("-F") || arg.starts_with("-v")) && arg.len() > 2 {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return ShellCommandSafety::Unknown;
        }
        program_index = Some(i);
        break;
    }

    let Some(idx) = program_index else {
        return ShellCommandSafety::ReadOnly;
    };
    let Some(program) = args.get(idx) else {
        return ShellCommandSafety::Unknown;
    };
    let result = classify_awk_script_safety(program);
    if result != ShellCommandSafety::ReadOnly {
        return result;
    }
    if classify_awk_script_safety(&args.join(" ")) == ShellCommandSafety::ReadOnly {
        ShellCommandSafety::ReadOnly
    } else {
        ShellCommandSafety::Unknown
    }
}

pub(crate) fn has_shell_brace_expansion(text: &str) -> bool {
    let mut brace_depth = 0usize;
    let mut previous_dot = false;
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            previous_dot = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            previous_dot = false;
            continue;
        }
        if ch == '{' {
            brace_depth += 1;
            previous_dot = false;
        } else if ch == '}' {
            brace_depth = brace_depth.saturating_sub(1);
            previous_dot = false;
        } else if brace_depth > 0 {
            if ch == ',' || (ch == '.' && previous_dot) {
                return true;
            }
            previous_dot = ch == '.';
        }
    }
    false
}

pub(crate) fn has_shell_pattern_expansion(text: &str) -> bool {
    let mut escaped = false;
    for ch in text.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if matches!(ch, '[' | '*' | '?') {
            return true;
        }
    }
    has_shell_brace_expansion(text)
}
