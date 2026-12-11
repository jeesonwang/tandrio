use std::{borrow::Cow, ops::Range};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMention<'a> {
    pub span: Range<usize>,
    pub path: Cow<'a, str>,
    pub quoted: bool,
    pub lines: MentionLines,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MentionLines {
    Whole,
    Inclusive { start: u32, end: u32 },
    Invalid,
}

/// Scan whitespace-delimited file mentions and report their byte spans in `text`.
pub fn scan_mentions(text: &str) -> impl Iterator<Item = FileMention<'_>> {
    let mut rest = text;
    std::iter::from_fn(move || loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return None;
        }
        let start = text.len() - rest.len();
        let Some(token) = rest.strip_prefix('@') else {
            rest = &rest[word_end(rest)..];
            continue;
        };
        if let Some(contents) = token.strip_prefix('"') {
            // On malformed syntax, resume at the next word after the opening quote.
            // A quote from a later mention may have been mistaken for our closing quote.
            rest = &contents[word_end(contents)..];
            let Some((path, Some(after_quote))) = parse_quoted_path(contents) else {
                continue;
            };
            let suffix_end = word_end(after_quote);
            let lines = match &after_quote[..suffix_end] {
                "" => MentionLines::Whole,
                suffix => match suffix.strip_prefix(':').and_then(parse_line_suffix) {
                    Some(lines) => lines,
                    None => continue,
                },
            };
            rest = &after_quote[suffix_end..];
            if !path.is_empty() {
                return Some(FileMention {
                    span: start..text.len() - rest.len(),
                    path,
                    quoted: true,
                    lines,
                });
            }
        } else {
            let (token, tail) = token.split_at(word_end(token));
            rest = tail;
            if !token.is_empty() {
                let (path, lines) = token
                    .rsplit_once(':')
                    .filter(|(path, _)| !path.is_empty())
                    .and_then(|(path, suffix)| Some((path, parse_line_suffix(suffix)?)))
                    .unwrap_or((token, MentionLines::Whole));
                return Some(FileMention {
                    span: start..text.len() - rest.len(),
                    path: Cow::Borrowed(path),
                    quoted: false,
                    lines,
                });
            }
        }
    })
}

fn word_end(text: &str) -> usize {
    text.find(char::is_whitespace).unwrap_or(text.len())
}

/// Decode text after an opening quote. The tail follows the closing quote when
/// present. An unfinished path is available to the file picker on the same line.
pub fn parse_quoted_path(contents: &str) -> Option<(Cow<'_, str>, Option<&str>)> {
    let mut chars = contents.char_indices().peekable();
    let mut decoded = None::<String>;
    let mut literal_start = 0;
    while let Some((offset, ch)) = chars.next() {
        match ch {
            '"' => {
                return Some((
                    finish_quoted_path(contents, decoded, literal_start, offset),
                    Some(&contents[offset + 1..]),
                ));
            }
            '\\' if matches!(chars.peek(), Some((_, '"' | '\\'))) => {
                let (escaped_at, escaped) = chars.next().expect("peeked escape");
                let path = decoded.get_or_insert_with(String::new);
                path.push_str(&contents[literal_start..offset]);
                path.push(escaped);
                literal_start = escaped_at + 1;
            }
            '\r' | '\n' => return None,
            _ => {}
        }
    }
    Some((
        finish_quoted_path(contents, decoded, literal_start, contents.len()),
        None,
    ))
}

fn finish_quoted_path(
    contents: &str,
    decoded: Option<String>,
    literal_start: usize,
    end: usize,
) -> Cow<'_, str> {
    match decoded {
        Some(mut path) => {
            path.push_str(&contents[literal_start..end]);
            Cow::Owned(path)
        }
        None => Cow::Borrowed(&contents[..end]),
    }
}

/// Parse the text after a colon. A nonnumeric suffix may be part of a filename.
pub fn parse_line_suffix(suffix: &str) -> Option<MentionLines> {
    let mut parts = suffix
        .split('-')
        .map(|part| part.strip_prefix('L').unwrap_or(part));
    let start = parts.next()?;
    let end = parts.next().unwrap_or(start);
    if !suffix.bytes().any(|byte| byte.is_ascii_digit())
        || ![start, end]
            .into_iter()
            .chain(parts.clone())
            .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    if parts.next().is_some() {
        return Some(MentionLines::Invalid);
    }
    match (start.parse::<u32>(), end.parse::<u32>()) {
        (Ok(start), Ok(end)) if start > 0 && start <= end => {
            Some(MentionLines::Inclusive { start, end })
        }
        _ => Some(MentionLines::Invalid),
    }
}

/// Quote an exact path and append a line suffix, including its colon when present.
pub fn encode_quoted_mention(path: &str, suffix: &str) -> String {
    let mut token = String::with_capacity(path.len() + suffix.len() + 3);
    token.push_str("@\"");
    for ch in path.chars() {
        if matches!(ch, '"' | '\\') {
            token.push('\\');
        }
        token.push(ch);
    }
    token.push('"');
    token.push_str(suffix);
    token
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_mention_attaches_only_the_selected_range() {
        for suffix in [":3-8", ":L3-L8", ":3-L8", ":L3-8"] {
            let input = format!("Café @\"docs/design notes.md\"{suffix} after");
            let mention = scan_mentions(&input).next().unwrap();
            assert_eq!(mention.span.start, "Café ".len());
            assert_eq!(
                &input[mention.span.clone()],
                format!("@\"docs/design notes.md\"{suffix}")
            );
            if suffix == ":3-8" {
                assert_eq!(
                    &input[mention.span.clone()],
                    r#"@"docs/design notes.md":3-8"#
                );
            }
            assert!(mention.quoted);
            assert_eq!(mention.path, "docs/design notes.md");
            assert_eq!(mention.lines, MentionLines::Inclusive { start: 3, end: 8 });
        }
    }

    #[test]
    fn quoted_numeric_filename_and_legacy_single_line() {
        let mentions: Vec<_> = scan_mentions(r#"@"notes:3" @notes:3 @notes:foo"#).collect();
        let quoted_path = &mentions[0].path;
        assert_eq!(quoted_path, "notes:3");
        assert_eq!(mentions[0].lines, MentionLines::Whole);
        assert_eq!(mentions[1].path, "notes");
        assert_eq!(
            mentions[1].lines,
            MentionLines::Inclusive { start: 3, end: 3 }
        );
        assert_eq!(mentions[2].path, "notes:foo");
        assert_eq!(mentions[2].lines, MentionLines::Whole);
    }

    #[test]
    fn distinguishes_invalid_numeric_ranges_from_other_suffixes() {
        for suffix in ["0", "8-3", "4294967296", "L3-L0", "3-"] {
            assert_eq!(
                parse_line_suffix(suffix),
                Some(MentionLines::Invalid),
                "{suffix}"
            );
        }
        assert_eq!(parse_line_suffix("foo"), None);
    }

    #[test]
    fn malformed_quote_leaves_later_mentions_available() {
        for reference in ["@notes.txt", r#"@"notes.txt""#] {
            let input = format!(r#"@"unfinished while using {reference}"#);
            let mentions: Vec<_> = scan_mentions(&input).collect();
            assert_eq!(mentions.len(), 1, "{input}");
            assert_eq!(mentions[0].path, "notes.txt");
            assert_eq!(&input[mentions[0].span.clone()], reference);
        }
        let input = r#"@"draft @notes.txt and @archive.md" @readme.md"#;
        let paths: Vec<_> = scan_mentions(input).map(|mention| mention.path).collect();
        assert_eq!(paths, ["draft @notes.txt and @archive.md", "readme.md"]);
    }

    #[test]
    fn quoted_encoding_round_trips_and_prose_is_ignored() {
        let path = "docs/\"plan\" \\ notes.md";
        let token = encode_quoted_mention(path, ":L3-8");
        let text = format!("@ user@example.com \\@ignored {token} @\"unfinished");
        let mentions: Vec<_> = scan_mentions(&text).collect();
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].path, path);
        assert_eq!(&text[mentions[0].span.clone()], token);
    }
}
