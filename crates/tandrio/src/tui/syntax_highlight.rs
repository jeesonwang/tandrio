use std::ops::Range;
use std::path::Path;
use std::str::FromStr;
use std::sync::OnceLock;

use syntect::highlighting::{
    Color, FontStyle, Highlighter, ScopeSelectors, StyleModifier, Theme, ThemeItem, ThemeSettings,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

use super::{MdSpan, SpanRole, SpanStyle, TerminalColor};

static SYNTAX_SET: OnceLock<SyntaxSet> = OnceLock::new();
static THEME: OnceLock<Theme> = OnceLock::new();

fn syntax_set() -> &'static SyntaxSet {
    SYNTAX_SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

fn syntax_theme() -> &'static Theme {
    THEME.get_or_init(build_syntax_theme)
}

pub fn highlight_bash(source: &str) -> Vec<MdSpan> {
    let Some(syntax) = syntax_set().find_syntax_by_extension("sh") else {
        return plain_fallback(source);
    };
    match highlight_with(syntax, source) {
        Some(spans) => merge_adjacent(overlay_shell_words(spans, source)),
        None => plain_fallback(source),
    }
}

#[cfg(test)]
pub fn highlight_file_line(path: impl AsRef<Path>, text: &str) -> Vec<MdSpan> {
    let syntax = syntax_for_file(syntax_set(), path.as_ref());
    highlight_with(syntax, text).unwrap_or_else(|| plain_fallback(text))
}

pub fn highlight_file_lines(path: impl AsRef<Path>, lines: &[&str]) -> Vec<Vec<MdSpan>> {
    highlight_lines(syntax_for_file(syntax_set(), path.as_ref()), lines)
}

pub(crate) fn highlight_code_lines(language: &str, lines: &[&str]) -> Vec<Vec<MdSpan>> {
    let set = syntax_set();
    let token = language.split(',').next().unwrap_or(language);
    let syntax = set
        .find_syntax_by_token(token)
        .unwrap_or_else(|| set.find_syntax_plain_text());
    highlight_lines(syntax, lines)
}

fn highlight_lines(syntax: &SyntaxReference, lines: &[&str]) -> Vec<Vec<MdSpan>> {
    let syntax_set = syntax_set();
    let highlighter = Highlighter::new(syntax_theme());
    let mut parse_state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut highlighted = Vec::with_capacity(lines.len());

    for text in lines {
        let mut line = String::with_capacity(text.len() + 1);
        line.push_str(text);
        line.push('\n');
        let Some(mut spans) = highlight_line_with_state(
            &line,
            0,
            &mut parse_state,
            &mut stack,
            &highlighter,
            syntax_set,
        ) else {
            return lines.iter().map(|line| plain_fallback(line)).collect();
        };
        if let Some(last) = spans.last_mut().filter(|span| span.text.ends_with('\n')) {
            last.text.pop();
            if let Some(range) = &mut last.source_range {
                range.end = range.end.saturating_sub(1);
            }
        }
        spans.retain(|span| !span.text.is_empty());
        highlighted.push(merge_adjacent(spans));
    }
    highlighted
}

fn syntax_for_file<'a>(set: &'a SyntaxSet, path: &Path) -> &'a SyntaxReference {
    path.extension()
        .and_then(|ext| ext.to_str())
        .and_then(|ext| set.find_syntax_by_extension(ext))
        .unwrap_or_else(|| set.find_syntax_plain_text())
}

fn highlight_with(syntax: &SyntaxReference, text: &str) -> Option<Vec<MdSpan>> {
    let syntax_set = syntax_set();
    let highlighter = Highlighter::new(syntax_theme());
    let mut parse_state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut spans = Vec::new();
    let mut offset = 0usize;

    for line in text.split_inclusive('\n') {
        spans.extend(highlight_line_with_state(
            line,
            offset,
            &mut parse_state,
            &mut stack,
            &highlighter,
            syntax_set,
        )?);
        offset += line.len();
    }
    Some(merge_adjacent(spans))
}

fn highlight_line_with_state(
    line: &str,
    offset: usize,
    parse_state: &mut ParseState,
    stack: &mut ScopeStack,
    highlighter: &Highlighter<'_>,
    syntax_set: &SyntaxSet,
) -> Option<Vec<MdSpan>> {
    let ops = parse_state.parse_line(line, syntax_set).ok()?;
    let mut spans = Vec::new();
    let mut pos = 0usize;
    for (i, op) in ops {
        if i > pos {
            let chunk = &line[pos..i];
            if !chunk.is_empty() {
                spans.push(span_for(chunk, offset + pos, stack, highlighter));
            }
            pos = i;
        }
        stack.apply(&op).ok()?;
    }
    if pos < line.len() {
        let chunk = &line[pos..];
        if !chunk.is_empty() {
            spans.push(span_for(chunk, offset + pos, stack, highlighter));
        }
    }
    Some(spans)
}

// Syntect produces these distinct Tokyo Night tokens once. Resolve them
// at paint time, including for already cached code blocks and edit previews.
const COMMENT: (u8, u8, u8) = (0x56, 0x5F, 0x89);
const STRING: (u8, u8, u8) = (0x9E, 0xCE, 0x6A);
const NUMBER: (u8, u8, u8) = (0xFF, 0x9E, 0x64);
const KEYWORD: (u8, u8, u8) = (0xBB, 0x9A, 0xF7);
const OPERATOR: (u8, u8, u8) = (0x89, 0xDD, 0xFF);
const FUNCTION: (u8, u8, u8) = (0x7A, 0xA2, 0xF7);
const MACRO: (u8, u8, u8) = (0xF7, 0x76, 0x8E);
const TYPE: (u8, u8, u8) = (0x2A, 0xC3, 0xDE);
const MEMBER: (u8, u8, u8) = (0x7D, 0xCF, 0xFF);
const PARAMETER: (u8, u8, u8) = (0xE0, 0xAF, 0x68);

pub(super) fn syntax_rgb(theme: crate::ThemePreference, token: (u8, u8, u8)) -> (u8, u8, u8) {
    use crate::ThemePreference;
    let colors = match theme {
        ThemePreference::Oscura | ThemePreference::Terminal => return token,
        ThemePreference::Paper | ThemePreference::NeonPink | ThemePreference::KittyPink => {
            super::palette(theme)
        }
    };
    match token {
        COMMENT => colors.dim,
        STRING => colors.tool_path,
        NUMBER | PARAMETER => colors.writing,
        KEYWORD | MACRO => colors.accent_primary,
        OPERATOR => colors.fg_secondary,
        FUNCTION => colors.running,
        TYPE => colors.diff_hunk,
        MEMBER => colors.tool_number,
        _ => colors.fg,
    }
}

/// Tokyo Night hues. base16-ocean stays near-gray on the dark background.
fn build_syntax_theme() -> Theme {
    Theme {
        name: Some("tandrio".into()),
        author: None,
        settings: ThemeSettings {
            foreground: Some(theme_rgb(0xC0, 0xCA, 0xF5)),
            background: Some(theme_rgb(0x03, 0x03, 0x04)),
            ..ThemeSettings::default()
        },
        scopes: vec![
            theme_rule("comment", COMMENT, true),
            theme_rule("string", STRING, false),
            theme_rule("constant.numeric, constant.language", NUMBER, false),
            theme_rule("keyword, storage", KEYWORD, false),
            theme_rule("keyword.operator, punctuation", OPERATOR, false),
            theme_rule("entity.name.function, support.function, variable.function", FUNCTION, false),
            theme_rule("support.macro", MACRO, false),
            // Rust's bundled grammar leaves named types on meta.generic / meta.path.
            theme_rule("support.type, support.class, entity.name.type, entity.name.struct, entity.name.class, meta.generic, meta.path", TYPE, false),
            theme_rule("variable.other.member, variable.other.property", MEMBER, false),
            theme_rule("variable.parameter", PARAMETER, false),
        ],
    }
}

fn theme_rule(selector: &str, (r, g, b): (u8, u8, u8), italic: bool) -> ThemeItem {
    ThemeItem {
        scope: ScopeSelectors::from_str(selector)
            .unwrap_or_else(|err| panic!("syntax theme selector {selector:?}: {err}")),
        style: StyleModifier {
            foreground: Some(theme_rgb(r, g, b)),
            background: None,
            font_style: italic.then_some(FontStyle::ITALIC),
        },
    }
}

fn theme_rgb(r: u8, g: u8, b: u8) -> Color {
    Color { r, g, b, a: 0xFF }
}

fn span_for(text: &str, start: usize, stack: &ScopeStack, highlighter: &Highlighter<'_>) -> MdSpan {
    let role = role_from_stack(stack);
    let syn = highlighter.style_for_stack(stack.as_slice());
    let mut style = SpanStyle {
        role,
        fg: syntect_color(syn.foreground),
        ..SpanStyle::default()
    };
    if syn.font_style.contains(FontStyle::BOLD) {
        style.bold = true;
    }
    if syn.font_style.contains(FontStyle::ITALIC) {
        style.italic = true;
    }
    if syn.font_style.contains(FontStyle::UNDERLINE) {
        style.underline = true;
    }
    MdSpan {
        text: text.to_string(),
        style,
        source_range: Some(start as u64..(start + text.len()) as u64),
    }
}

fn role_from_stack(stack: &ScopeStack) -> SpanRole {
    for scope in stack.as_slice().iter().rev() {
        let name = scope.build_string();
        if name.starts_with("variable") {
            return SpanRole::ToolVariable;
        }
        if name.starts_with("string") {
            return SpanRole::ToolString;
        }
        if name.starts_with("keyword.operator") || name.starts_with("punctuation") {
            return SpanRole::ToolOperator;
        }
        if name.starts_with("keyword") || name.starts_with("storage") {
            return SpanRole::ToolKeyword;
        }
        if name.starts_with("comment") {
            return SpanRole::ToolComment;
        }
        if name.starts_with("support.function") || name.starts_with("entity.name.function") {
            return SpanRole::ToolCommand;
        }
        if name.starts_with("constant.numeric") {
            return SpanRole::ToolNumber;
        }
    }
    SpanRole::Plain
}

fn syntect_color(color: syntect::highlighting::Color) -> Option<TerminalColor> {
    if color.a == 0 {
        None
    } else {
        Some(TerminalColor::Syntax(color.r, color.g, color.b))
    }
}

fn plain_fallback(text: &str) -> Vec<MdSpan> {
    vec![MdSpan {
        text: text.to_string(),
        style: SpanStyle::default(),
        source_range: Some(0..text.len() as u64),
    }]
}

fn overlay_shell_words(mut spans: Vec<MdSpan>, source: &str) -> Vec<MdSpan> {
    let mut command_pos = true;
    let mut i = 0;
    while i < source.len() {
        let rest = &source[i..];
        if rest.starts_with(|c: char| c.is_whitespace()) {
            let n = rest
                .find(|c: char| !c.is_whitespace())
                .unwrap_or(rest.len());
            if rest[..n].contains('\n') {
                command_pos = true;
            }
            i += n;
            continue;
        }
        if rest.starts_with('#') && is_comment_at(&spans, i) {
            i += rest.find('\n').unwrap_or(rest.len());
            continue;
        }
        if let Some(len) = operator_len(rest) {
            if is_command_separator(&rest[..len]) {
                command_pos = true;
            }
            i += len;
            continue;
        }
        let (end, quoted) = word_end(source, i);
        let word = &source[i..end];
        if end == i {
            i += utf8_len(source.as_bytes()[i]);
            continue;
        }
        if command_pos {
            spans = apply_role(spans, i, end, SpanRole::ToolCommand);
            command_pos = false;
        } else if !quoted {
            let role = if !word.starts_with('-') && looks_like_unquoted_path(word) {
                SpanRole::ToolPath
            } else {
                SpanRole::ToolArgument
            };
            spans = apply_role(spans, i, end, role);
        }
        i = end;
    }
    spans
}

fn is_comment_at(spans: &[MdSpan], offset: usize) -> bool {
    spans.iter().any(|span| {
        span.style.role == SpanRole::ToolComment
            && span
                .source_range
                .as_ref()
                .is_some_and(|range| range.contains(&(offset as u64)))
    })
}

fn looks_like_unquoted_path(word: &str) -> bool {
    word.starts_with("~/")
        || word.starts_with('/')
        || word.starts_with("./")
        || word.starts_with("../")
        || word.contains('/')
}

fn is_command_separator(op: &str) -> bool {
    matches!(
        op,
        "&&" | "||" | "|" | "|&" | ";" | "&" | "(" | ")" | "{" | "}"
    )
}

fn operator_len(s: &str) -> Option<usize> {
    if s.starts_with("&&")
        || s.starts_with("||")
        || s.starts_with(">>")
        || s.starts_with("<<")
        || s.starts_with("|&")
    {
        Some(2)
    } else if s.as_bytes().first().copied().is_some_and(is_ascii_operator) {
        Some(1)
    } else {
        None
    }
}

fn is_ascii_operator(c: u8) -> bool {
    matches!(
        c,
        b'&' | b'|' | b';' | b'(' | b')' | b'{' | b'}' | b'<' | b'>'
    )
}

fn word_end(source: &str, start: usize) -> (usize, bool) {
    let bytes = source.as_bytes();
    let mut i = start;
    let mut had_quote = false;
    while i < bytes.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() || is_ascii_operator(c) {
            break;
        }
        match c {
            b'\\' if i + 1 < bytes.len() => {
                i += 1;
                i += utf8_len(bytes[i]);
            }
            b'\'' => {
                had_quote = true;
                i += 1;
                while i < bytes.len() && bytes[i] != b'\'' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b'"' => {
                had_quote = true;
                i += 1;
                while i < bytes.len() && bytes[i] != b'"' {
                    if bytes[i] == b'\\' && i + 1 < bytes.len() {
                        i += 1;
                        i += utf8_len(bytes[i]);
                    } else {
                        i += utf8_len(bytes[i]);
                    }
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            _ => i += utf8_len(c),
        }
    }
    (i, had_quote)
}

fn apply_role(spans: Vec<MdSpan>, start: usize, end: usize, role: SpanRole) -> Vec<MdSpan> {
    if start >= end {
        return spans;
    }
    let mut out = Vec::with_capacity(spans.len() + 2);
    let mut cursor = 0usize;
    for span in spans {
        let span_start = cursor;
        let span_end = cursor + span.text.len();
        cursor = span_end;
        if span_end <= start || span_start >= end {
            out.push(span);
            continue;
        }
        // Preserve grammar-classified syntax when overlaying ordinary shell words.
        // Command-position words can still receive the palette's command color.
        if matches!(
            span.style.role,
            SpanRole::ToolString
                | SpanRole::ToolVariable
                | SpanRole::ToolOperator
                | SpanRole::ToolKeyword
                | SpanRole::ToolComment
                | SpanRole::ToolNumber
        ) || (span.style.role == SpanRole::ToolCommand && role != SpanRole::ToolCommand)
        {
            out.push(span);
            continue;
        }
        let local_start = start.max(span_start) - span_start;
        let local_end = end.min(span_end) - span_start;
        if local_start > 0 {
            out.push(slice_span(&span, 0, local_start));
        }
        if local_end > local_start {
            let mut mid = slice_span(&span, local_start, local_end);
            mid.style.role = role;
            mid.style.fg = None;
            mid.style.bg = None;
            out.push(mid);
        }
        if local_end < span.text.len() {
            out.push(slice_span(&span, local_end, span.text.len()));
        }
    }
    out
}

fn slice_span(span: &MdSpan, start: usize, end: usize) -> MdSpan {
    let source_range = span.source_range.as_ref().map(|range| {
        let from = range.start + start as u64;
        from..from + (end - start) as u64
    });
    MdSpan {
        text: span.text[start..end].to_string(),
        style: span.style,
        source_range,
    }
}

fn merge_adjacent(spans: Vec<MdSpan>) -> Vec<MdSpan> {
    let mut out: Vec<MdSpan> = Vec::new();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if last.style == span.style && ranges_touch(&last.source_range, &span.source_range) {
                last.text.push_str(&span.text);
                if let (Some(left), Some(right)) = (last.source_range.as_mut(), span.source_range) {
                    left.end = right.end;
                }
                continue;
            }
        }
        out.push(span);
    }
    out
}

fn ranges_touch(left: &Option<Range<u64>>, right: &Option<Range<u64>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => left.end == right.start,
        (None, None) => true,
        _ => false,
    }
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first < 0xE0 {
        2
    } else if first < 0xF0 {
        3
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::tui::markdown::{MdSpan, SpanRole};

    fn concat(spans: &[MdSpan]) -> String {
        spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn role_text(spans: &[MdSpan], role: SpanRole) -> String {
        spans
            .iter()
            .filter(|s| s.style.role == role)
            .map(|s| s.text.as_str())
            .collect()
    }

    fn style_at_text(spans: &[MdSpan], source: &str, text: &str) -> SpanStyle {
        let offset = source.find(text).expect("text in source") as u64;
        spans
            .iter()
            .find(|span| {
                span.source_range
                    .as_ref()
                    .is_some_and(|range| range.contains(&offset))
            })
            .expect("span at source offset")
            .style
    }

    #[test]
    fn bash_highlight_preserves_shell_syntax_colors() {
        let syntax = syntax_set().find_syntax_by_extension("sh").unwrap();
        let cases: &[(&str, &[&str])] = &[
            (
                "for item in a b; do echo \"$item\"; done",
                &["for", "in a", "do echo", "echo"],
            ),
            ("if test -f ./a; then cat ./a; fi", &["if", "then", "fi"]),
            ("echo $((1 + 2))", &["1", "+", "2"]),
        ];
        for &(source, syntax_text) in cases {
            let raw = highlight_with(syntax, source).expect("shell grammar");
            let spans = highlight_bash(source);
            assert_eq!(concat(&spans), source);
            for text in syntax_text {
                let actual = style_at_text(&spans, source, text);
                let expected = style_at_text(&raw, source, text);
                assert_eq!(actual.fg, expected.fg, "{text:?} in {source:?}");
                assert_ne!(
                    actual.role,
                    SpanRole::ToolArgument,
                    "{text:?} in {source:?}"
                );
            }
        }
    }

    #[test]
    fn bash_highlight_parameter_length_does_not_start_comment() {
        for (source, path) in [
            ("echo ${#HOME} && cat ./file.rs", "./file.rs"),
            ("echo ${#items[@]} && ls /tmp", "/tmp"),
        ] {
            let spans = highlight_bash(source);
            assert_eq!(concat(&spans), source);
            let style = style_at_text(&spans, source, path);
            assert_eq!(style.role, SpanRole::ToolPath, "{source:?}: {spans:?}");
            assert_eq!(style.fg, None, "path receives the palette color");
        }
    }

    #[test]
    fn bash_highlight_preserves_real_comments_and_literal_hashes() {
        let source = "echo hello # note ./ignored && echo words\nprintf ./kept";
        let syntax = syntax_set().find_syntax_by_extension("sh").unwrap();
        let raw = highlight_with(syntax, source).expect("shell grammar");
        let spans = highlight_bash(source);
        assert_eq!(concat(&spans), source);
        for text in ["note", "./ignored", "words"] {
            let actual = style_at_text(&spans, source, text);
            assert_eq!(actual.fg, style_at_text(&raw, source, text).fg);
            assert_ne!(actual.role, SpanRole::ToolArgument);
            assert_ne!(actual.role, SpanRole::ToolPath);
        }
        assert_eq!(
            style_at_text(&spans, source, "./kept").role,
            SpanRole::ToolPath
        );
        for source in [
            "echo '# literal' ./kept",
            "echo \\#literal ./kept",
            "cat <<EOF\n# literal\nEOF\nls ./kept",
        ] {
            let spans = highlight_bash(source);
            assert_eq!(concat(&spans), source);
            assert_eq!(
                style_at_text(&spans, source, "./kept").role,
                SpanRole::ToolPath,
                "{source:?}: {spans:?}"
            );
        }
    }

    #[test]
    fn bash_highlight_preserves_text_and_distinguishes_categories() {
        let source = "cd /tmp && printf '%s' \"$HOME\" --verbose";
        let spans = highlight_bash(source);
        assert_eq!(
            spans.iter().map(|s| s.text.as_str()).collect::<String>(),
            source
        );
        assert!(spans
            .iter()
            .any(|s| s.style.fg.is_some() || !matches!(s.style.role, SpanRole::Plain)));
        assert!(spans.windows(2).any(|pair| pair[0].style != pair[1].style));
    }

    #[test]
    fn bash_highlight_overlays_command_argument_path_and_keeps_quotes_and_vars() {
        let source =
            "cd /tmp && printf '%s' \"$HOME\" --verbose hello # note words\nprintf prefix$HOME";
        let spans = highlight_bash(source);
        assert_eq!(concat(&spans), source);
        assert!(
            role_text(&spans, SpanRole::ToolCommand).contains("cd"),
            "command-position cd: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolCommand).contains("printf"),
            "command-position printf after &&: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolPath).contains("/tmp"),
            "unquoted path: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolArgument).contains("--verbose"),
            "leading-dash argument: {spans:?}"
        );
        let arguments = role_text(&spans, SpanRole::ToolArgument);
        assert!(
            arguments.contains("hello") && arguments.contains("prefix"),
            "bare arguments receive the argument role: {spans:?}"
        );
        assert!(
            !arguments.contains("note") && !arguments.contains("words"),
            "comment text is not an argument: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolString).contains("%s"),
            "quoted string remains string: {spans:?}"
        );
        assert_eq!(
            role_text(&spans, SpanRole::ToolVariable)
                .matches("HOME")
                .count(),
            2,
            "quoted and unquoted expansions retain ToolVariable: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolOperator).contains("&&"),
            "keyword/operator scope: {spans:?}"
        );
    }

    #[test]
    fn bash_highlight_does_not_treat_quoted_path_as_tool_path() {
        let source = "echo './foo' \"/tmp\"";
        let spans = highlight_bash(source);
        assert_eq!(concat(&spans), source);
        assert!(
            !role_text(&spans, SpanRole::ToolPath).contains("./foo"),
            "quoted ./foo must stay a string: {spans:?}"
        );
        assert!(
            !role_text(&spans, SpanRole::ToolPath).contains("/tmp"),
            "quoted /tmp must stay a string: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolString).contains("./foo")
                || role_text(&spans, SpanRole::ToolString).contains("/tmp"),
            "quoted spans remain strings: {spans:?}"
        );
    }

    #[test]
    fn bash_highlight_unclosed_quote_with_escaped_utf8_preserves_text() {
        let source = "\"\\é";
        let spans = highlight_bash(source);
        assert_eq!(concat(&spans), source);
    }

    #[test]
    fn rust_highlight_keeps_saturated_keyword_type_string_and_operator_colors() {
        let source = "fn attach(lines: &mut Vec<PaintedLine>, n: usize) {\n    lines.is_empty();\n    LineStyle::Plain;\n    let s = \"hi\";\n}";
        let spans = highlight_file_lines(Path::new("app.rs"), &source.lines().collect::<Vec<_>>());
        assert_eq!(
            spans
                .iter()
                .flat_map(|line| line.iter().map(|span| span.text.as_str()))
                .collect::<String>(),
            source.replace('\n', "")
        );
        let colored = spans
            .iter()
            .flatten()
            .filter_map(|span| match span.style.fg {
                Some(TerminalColor::Syntax(r, g, b)) => Some((span.text.as_str(), (r, g, b))),
                _ => None,
            })
            .collect::<Vec<_>>();
        let color_of = |needle: &str| {
            colored
                .iter()
                .find(|(text, _)| *text == needle || text.contains(needle))
                .map(|(_, color)| *color)
        };
        assert_eq!(
            color_of("fn"),
            Some((0xBB, 0x9A, 0xF7)),
            "keyword: {colored:?}"
        );
        assert_eq!(
            color_of("let"),
            Some((0xBB, 0x9A, 0xF7)),
            "let: {colored:?}"
        );
        assert_eq!(
            color_of("attach"),
            Some((0x7A, 0xA2, 0xF7)),
            "function: {colored:?}"
        );
        assert_eq!(
            color_of("is_empty"),
            Some((0x7A, 0xA2, 0xF7)),
            "call: {colored:?}"
        );
        assert_eq!(
            color_of("Vec"),
            Some((0x2A, 0xC3, 0xDE)),
            "type: {colored:?}"
        );
        assert_eq!(
            color_of("PaintedLine"),
            Some((0x2A, 0xC3, 0xDE)),
            "type arg: {colored:?}"
        );
        assert_eq!(
            color_of("LineStyle"),
            Some((0x2A, 0xC3, 0xDE)),
            "path: {colored:?}"
        );
        assert_eq!(
            color_of("&"),
            Some((0x89, 0xDD, 0xFF)),
            "operator: {colored:?}"
        );
        assert_eq!(
            color_of("hi"),
            Some((0x9E, 0xCE, 0x6A)),
            "string: {colored:?}"
        );
    }

    #[test]
    fn highlight_file_line_preserves_text_and_highlights_rust() {
        let source = "fn main() { let x = \"hi\"; }";
        let spans = highlight_file_line(Path::new("app.rs"), source);
        assert_eq!(concat(&spans), source);
        assert!(
            spans
                .iter()
                .any(|s| s.style.fg.is_some() || !matches!(s.style.role, SpanRole::Plain)),
            "rust line should be highlighted: {spans:?}"
        );
        assert!(
            role_text(&spans, SpanRole::ToolString).contains("hi"),
            "string scope maps to ToolString: {spans:?}"
        );
    }

    #[test]
    fn highlight_file_line_unknown_extension_preserves_text() {
        let source = "hello world";
        let spans = highlight_file_line(Path::new("file.unknownextxyz"), source);
        assert_eq!(concat(&spans), source);
        assert!(spans.iter().all(|s| s.source_range.is_some()));
    }

    #[test]
    fn extensionless_file_highlighting_does_not_sniff_file_contents() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("script");
        std::fs::write(&path, "#!/bin/bash\necho hi\n").expect("write script");

        let syntax = syntax_for_file(syntax_set(), &path);
        assert_eq!(syntax.name, "Plain Text");
    }

    #[test]
    fn highlight_fallback_keeps_text_and_source_range() {
        let source = "cd /tmp";
        let spans = highlight_bash(source);
        assert_eq!(concat(&spans), source);
        let mut pos = 0u64;
        for span in &spans {
            let range = span.source_range.as_ref().expect("source range");
            assert_eq!(range.start, pos);
            assert_eq!((range.end - range.start) as usize, span.text.len());
            pos = range.end;
        }
        assert_eq!(pos, source.len() as u64);
    }
}
