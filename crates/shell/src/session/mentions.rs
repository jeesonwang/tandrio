use std::path::{Component, Path};

use tools::{resolve_path, workspace_display_path, ReadGuardPhase, ReadPathGuard, SessionPolicy};

use super::events::{SessionEvent, SessionEventSender};

const MAX_ATTACH_BYTES: usize = 256 * 1024;
const NUL_SCAN_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMention {
    pub path: String,
    pub start: Option<u32>,
    pub end: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachSkip {
    Binary,
    TooLarge,
    Denied,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AttachResult {
    pub blocks: Vec<String>,
    pub skips: Vec<(String, AttachSkip)>,
}

pub fn parse_file_mentions(text: &str) -> Vec<FileMention> {
    text.split_whitespace().filter_map(parse_token).collect()
}

fn parse_token(token: &str) -> Option<FileMention> {
    let rest = token.strip_prefix('@')?;
    if rest.is_empty() {
        return None;
    }
    Some(parse_path_and_range(rest))
}

fn parse_path_and_range(rest: &str) -> FileMention {
    let Some((path, suffix)) = rest.rsplit_once(':') else {
        return FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        };
    };
    if path.is_empty() {
        return FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        };
    }
    match parse_range_suffix(suffix) {
        Some((start, end)) => FileMention {
            path: path.to_string(),
            start: Some(start),
            end,
        },
        None => FileMention {
            path: rest.to_string(),
            start: None,
            end: None,
        },
    }
}

fn parse_range_suffix(suffix: &str) -> Option<(u32, Option<u32>)> {
    if let Some((start, end)) = suffix.split_once('-') {
        let start = parse_line_number(start)?;
        let end = parse_line_number(end)?;
        if start < 1 || end < start {
            return None;
        }
        Some((start, Some(end)))
    } else {
        let start = parse_line_number(suffix)?;
        if start < 1 {
            return None;
        }
        Some((start, None))
    }
}

fn parse_line_number(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

pub fn emit_attach_skip_notices(events: &SessionEventSender, skips: &[(String, AttachSkip)]) {
    for (path, skip) in skips {
        let text = match skip {
            AttachSkip::Binary => format!("skipped binary: {path}"),
            AttachSkip::TooLarge => format!("skipped (too large): {path}"),
            AttachSkip::Denied => format!("skipped (denied): {path}"),
        };
        let _ = events.send(SessionEvent::Notice { text });
    }
}

pub fn attach_mentions(cwd: &Path, policy: &SessionPolicy, text: &str) -> AttachResult {
    let mut result = AttachResult::default();
    let Ok(cwd_canon) = cwd.canonicalize() else {
        return result;
    };
    let guard = ReadPathGuard::from_policy(policy, cwd.to_path_buf());
    for mention in parse_file_mentions(text) {
        match attach_one(cwd, &cwd_canon, &guard, &mention) {
            AttachOne::Block(block) => result.blocks.push(block),
            AttachOne::Skip(path, skip) => result.skips.push((path, skip)),
            AttachOne::Omit => {}
        }
    }
    result
}

enum AttachOne {
    Block(String),
    Skip(String, AttachSkip),
    Omit,
}

fn has_parent_segment(path: &str) -> bool {
    Path::new(path)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
}

fn under_root(root: &Path, path: &Path) -> bool {
    path == root || path.strip_prefix(root).is_ok()
}

fn attach_one(
    cwd: &Path,
    cwd_canon: &Path,
    guard: &ReadPathGuard,
    mention: &FileMention,
) -> AttachOne {
    if mention.path.is_empty() || has_parent_segment(&mention.path) {
        return AttachOne::Omit;
    }
    let resolved = resolve_path(cwd, &mention.path);
    let Ok(canon) = resolved.canonicalize() else {
        return AttachOne::Omit;
    };
    if !under_root(cwd_canon, &canon) || !canon.is_file() {
        return AttachOne::Omit;
    }
    let display = workspace_display_path(cwd, &mention.path);
    if guard.blocks_read(&resolved, &ReadGuardPhase::Preview) {
        return AttachOne::Skip(display, AttachSkip::Denied);
    }
    let Ok(bytes) = std::fs::read(&canon) else {
        return AttachOne::Omit;
    };
    let scan = bytes.len().min(NUL_SCAN_BYTES);
    if bytes[..scan].contains(&0) {
        return AttachOne::Skip(display, AttachSkip::Binary);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return AttachOne::Skip(display, AttachSkip::Binary);
    };
    let body = match mention.start {
        Some(start) => slice_lines(&text, start, mention.end.unwrap_or(start)),
        None => text,
    };
    if body.len() > MAX_ATTACH_BYTES {
        return AttachOne::Skip(display, AttachSkip::TooLarge);
    }
    AttachOne::Block(format_block(&display, mention.start, mention.end, &body))
}

fn slice_lines(text: &str, start: u32, end: u32) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    let start_idx = (start as usize).saturating_sub(1).min(total);
    let end_idx = (end as usize).min(total);
    if start_idx >= end_idx {
        String::new()
    } else {
        lines[start_idx..end_idx].join("\n")
    }
}

fn format_block(path: &str, start: Option<u32>, end: Option<u32>, body: &str) -> String {
    let lines_attr = match start {
        Some(start) => {
            let end = end.unwrap_or(start);
            format!(" lines=\"{start}-{end}\"")
        }
        None => String::new(),
    };
    let mut block = format!("<attached_file path=\"{path}\"{lines_attr}>\n{body}");
    if !body.ends_with('\n') {
        block.push('\n');
    }
    block.push_str("</attached_file>");
    block
}

#[cfg(test)]
mod tests {
    use super::*;
    use tools::{PermissionPolicy, PermissionRule, RuleAction, RuleTool, SessionPolicy};

    fn allow_policy() -> SessionPolicy {
        SessionPolicy::default()
    }

    fn deny_env_policy() -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::compile(&[PermissionRule {
                action: RuleAction::Deny,
                tool: RuleTool::Read,
                pattern: Some("**/.env".into()),
            }])
            .unwrap(),
            ..SessionPolicy::default()
        }
    }

    #[test]
    fn parse_file_mentions_extracts_line_range() {
        let got = parse_file_mentions("look at @src/a.rs:2-3 and @lib.rs:10 please");
        assert_eq!(
            got,
            vec![
                FileMention {
                    path: "src/a.rs".into(),
                    start: Some(2),
                    end: Some(3),
                },
                FileMention {
                    path: "lib.rs".into(),
                    start: Some(10),
                    end: None,
                },
            ]
        );
    }

    #[test]
    fn invalid_range_is_treated_as_path() {
        let got = parse_file_mentions("@src/a.rs:0-1 @src/a.rs:3-1 @src/a.rs:foo");
        assert_eq!(
            got,
            vec![
                FileMention {
                    path: "src/a.rs:0-1".into(),
                    start: None,
                    end: None,
                },
                FileMention {
                    path: "src/a.rs:3-1".into(),
                    start: None,
                    end: None,
                },
                FileMention {
                    path: "src/a.rs:foo".into(),
                    start: None,
                    end: None,
                },
            ]
        );
    }

    #[test]
    fn range_mention_attaches_sliced_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/a.rs"),
            "fn first() {}\nfn second() {}\nfn third() {}\n",
        )
        .unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "please see @src/a.rs:2-3");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec![concat!(
                "<attached_file path=\"src/a.rs\" lines=\"2-3\">\n",
                "fn second() {}\n",
                "fn third() {}\n",
                "</attached_file>"
            )
            .to_string()]
        );
    }

    #[test]
    fn full_file_block_omits_lines_attribute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello\n").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "see @note.txt");
        assert_eq!(result.skips, vec![]);
        assert_eq!(
            result.blocks,
            vec!["<attached_file path=\"note.txt\">\nhello\n</attached_file>".to_string()]
        );
    }

    #[test]
    fn parent_dir_escape_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "ok\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "read @src/../src/a.rs and @../etc/passwd",
        );
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn file_over_256kib_is_too_large() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = vec![b'a'; 256 * 1024 + 1];
        std::fs::write(dir.path().join("big.txt"), &bytes).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@big.txt");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("big.txt".into(), AttachSkip::TooLarge)]);
    }

    #[test]
    fn nul_in_prefix_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bin.dat"), b"hello\0world").unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bin.dat");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bin.dat".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn email_address_is_not_attached() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("user@example.com"), "mail-body\n").unwrap();
        let result = attach_mentions(
            dir.path(),
            &allow_policy(),
            "contact user@example.com please",
        );
        assert_eq!(
            parse_file_mentions("contact user@example.com please"),
            vec![]
        );
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }

    #[test]
    fn denied_read_path_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
        let result = attach_mentions(dir.path(), &deny_env_policy(), "see @.env");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![(".env".into(), AttachSkip::Denied)]);
    }

    #[test]
    fn invalid_utf8_is_binary() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.txt"), [0xff, 0xfe]).unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@bad.txt");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![("bad.txt".into(), AttachSkip::Binary)]);
    }

    #[test]
    fn missing_file_is_omitted() {
        let dir = tempfile::tempdir().unwrap();
        let result = attach_mentions(dir.path(), &allow_policy(), "@no-such.rs");
        assert_eq!(result.blocks, vec![] as Vec<String>);
        assert_eq!(result.skips, vec![]);
    }
}
