#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Plain,
    Bold,
    Italic,
    Code,
    Dim,
}

pub struct MdSpan {
    pub text: String,
    pub mark: Mark,
}

/// One group of spans per source line; does not wrap.
pub fn parse_markdown(src: &str) -> Vec<Vec<MdSpan>> {
    let mut rows = Vec::new();
    let mut in_fence = false;

    for line in src.lines() {
        if line.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }

        if in_fence {
            rows.push(vec![MdSpan {
                text: line.to_string(),
                mark: Mark::Plain,
            }]);
            continue;
        }

        if let Some(rest) = strip_heading(line) {
            rows.push(vec![MdSpan {
                text: rest.to_string(),
                mark: Mark::Bold,
            }]);
            continue;
        }

        if let Some((prefix, rest)) = strip_list_prefix(line) {
            let mut spans = Vec::new();
            spans.push(MdSpan {
                text: prefix.to_string(),
                mark: Mark::Plain,
            });
            spans.extend(parse_inline(rest));
            rows.push(spans);
            continue;
        }

        rows.push(parse_inline(line));
    }

    rows
}

fn strip_heading(line: &str) -> Option<&str> {
    for prefix in ["### ", "## ", "# "] {
        if let Some(rest) = line.strip_prefix(prefix) {
            return Some(rest);
        }
    }
    None
}

fn strip_list_prefix(line: &str) -> Option<(&str, &str)> {
    if let Some(rest) = line.strip_prefix("- ") {
        return Some(("- ", rest));
    }
    if let Some(rest) = line.strip_prefix("* ") {
        return Some(("* ", rest));
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 && i + 1 < bytes.len() && bytes[i] == b'.' && bytes[i + 1] == b' ' {
        return Some((&line[..i + 2], &line[i + 2..]));
    }
    None
}

fn parse_inline(s: &str) -> Vec<MdSpan> {
    let mut spans = Vec::new();
    let mut plain = String::new();
    let bytes = s.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if let Some(end) = find_byte(bytes, i + 1, b'`') {
                flush_plain(&mut plain, &mut spans);
                spans.push(MdSpan {
                    text: s[i + 1..end].to_string(),
                    mark: Mark::Code,
                });
                i = end + 1;
                continue;
            }
        }

        if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            if let Some(end) = find_slice(bytes, i + 2, b"**") {
                flush_plain(&mut plain, &mut spans);
                spans.push(MdSpan {
                    text: s[i + 2..end].to_string(),
                    mark: Mark::Bold,
                });
                i = end + 2;
                continue;
            }
        }

        if bytes[i] == b'*' {
            if let Some(end) = find_byte(bytes, i + 1, b'*') {
                flush_plain(&mut plain, &mut spans);
                spans.push(MdSpan {
                    text: s[i + 1..end].to_string(),
                    mark: Mark::Italic,
                });
                i = end + 1;
                continue;
            }
        }

        let len = utf8_len(bytes[i]);
        plain.push_str(&s[i..i + len]);
        i += len;
    }

    flush_plain(&mut plain, &mut spans);
    spans
}

fn flush_plain(plain: &mut String, spans: &mut Vec<MdSpan>) {
    if !plain.is_empty() {
        spans.push(MdSpan {
            text: std::mem::take(plain),
            mark: Mark::Plain,
        });
    }
}

fn find_byte(hay: &[u8], from: usize, needle: u8) -> Option<usize> {
    hay[from..]
        .iter()
        .position(|&b| b == needle)
        .map(|p| from + p)
}

fn find_slice(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > hay.len() {
        return None;
    }
    hay[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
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
    use super::*;

    #[test]
    fn bold_and_list_and_fence() {
        let src = "**hi**\n- item\n```\ncode **not**\n```\n";
        let rows = parse_markdown(src);
        assert_eq!(rows[0][0].mark, Mark::Bold);
        assert_eq!(rows[0][0].text, "hi");
        assert!(rows[1].iter().any(|s| s.text.contains("item")));
        let code_line = rows
            .iter()
            .find(|row| row.iter().any(|s| s.text.contains("not")))
            .unwrap();
        assert!(code_line
            .iter()
            .all(|s| s.mark == Mark::Code || s.text.contains("not")));
    }

    #[test]
    fn unclosed_fence_does_not_panic() {
        let rows = parse_markdown("```\nstill");
        assert!(!rows.is_empty());
    }

    #[test]
    fn fence_is_preformatted_plain_without_markers() {
        let src = "```bash\nexport KEY=1\ncode **not**\n```\n";
        let rows = parse_markdown(src);
        assert!(
            rows.iter().all(|row| {
                row.iter()
                    .all(|s| !s.text.contains('`') && s.text != "bash")
            }),
            "fence markers should not be emitted"
        );
        let lines: Vec<String> = rows
            .iter()
            .map(|row| row.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(
            lines,
            vec!["export KEY=1".to_string(), "code **not**".to_string()]
        );
        assert!(rows
            .iter()
            .all(|row| row.iter().all(|s| s.mark == Mark::Plain)));
    }
}
