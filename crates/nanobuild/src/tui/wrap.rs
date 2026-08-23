use unicode_width::UnicodeWidthChar;

pub const TIMESTAMP_COLS: usize = 11;

pub fn content_width(term_width: usize) -> usize {
    if term_width < 40 {
        term_width
    } else {
        term_width.saturating_sub(TIMESTAMP_COLS)
    }
}

fn display_width(c: char) -> usize {
    UnicodeWidthChar::width(c).unwrap_or(0)
}

/// Wrap by unicode display width. ASCII breaks on spaces; CJK may break
/// between chars; overlong tokens split by width. `width == 0` → empty.
pub fn wrap_display(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return Vec::new();
    }

    let mut lines: Vec<String> = Vec::new();
    let mut line = String::new();
    let mut line_w: usize = 0;
    // Byte index of last ASCII whitespace in `line`, and display width before it.
    let mut last_ws: Option<(usize, usize)> = None;

    for c in text.chars() {
        if c == '\n' {
            lines.push(std::mem::take(&mut line));
            line_w = 0;
            last_ws = None;
            continue;
        }

        let cw = display_width(c);
        if cw == 0 {
            line.push(c);
            continue;
        }

        if line_w + cw <= width {
            if c.is_ascii_whitespace() {
                last_ws = Some((line.len(), line_w));
            }
            line.push(c);
            line_w += cw;
            continue;
        }

        // Does not fit on the current line.
        if c.is_ascii_whitespace() {
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                line_w = 0;
                last_ws = None;
            }
            continue;
        }

        if let Some((ws_idx, w_before)) = last_ws {
            let rest = line[ws_idx + 1..].to_string();
            let ws_char = line[ws_idx..].chars().next().unwrap();
            let ws_w = display_width(ws_char);
            let rest_w = line_w - w_before - ws_w;
            line.truncate(ws_idx);
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            } else {
                line.clear();
            }
            line = rest;
            line_w = rest_w;
            last_ws = None;

            if line_w + cw <= width {
                line.push(c);
                line_w += cw;
            } else {
                if !line.is_empty() {
                    lines.push(std::mem::take(&mut line));
                }
                line.push(c);
                line_w = cw;
                if line_w > width {
                    lines.push(std::mem::take(&mut line));
                    line_w = 0;
                }
            }
        } else {
            // No whitespace break: split between chars (CJK / overlong token).
            if !line.is_empty() {
                lines.push(std::mem::take(&mut line));
            }
            line.push(c);
            line_w = cw;
            if line_w > width {
                lines.push(std::mem::take(&mut line));
                line_w = 0;
            }
        }
    }

    if !line.is_empty() {
        lines.push(line);
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn cjk_regression_does_not_eat_timestamp() {
        let text = "我是 **nanobuild**，一个 CLI 编程助手。我在这个 git 仓库里工作，可以通过文件读写、bash 命令、搜索等工具来帮你开发、修改和调试代码。";
        let width = content_width(80);
        let lines = wrap_display(text, width);
        for line in &lines {
            assert!(!line.contains("23/2026"), "{line}");
            assert!(!line.contains("PM"), "{line} must not append timestamp");
            assert!(UnicodeWidthStr::width(line.as_str()) <= width);
        }
    }

    #[test]
    fn ascii_breaks_on_spaces() {
        let lines = wrap_display("hello world from nanobuild", 11);
        assert_eq!(lines, vec!["hello world", "from", "nanobuild"]);
    }

    #[test]
    fn content_width_reserves_timestamp() {
        assert_eq!(content_width(80), 69);
        assert_eq!(content_width(20), 20); // < 40：不留时间列
    }
}
