use std::path::PathBuf;

use tree_sitter::Node;

use super::{get_argument_nodes, node_text, parse_shell_tree, unquote_argument};

/// Statically predictable bytes of one literal shell output redirect.
#[derive(Debug, PartialEq, Eq)]
pub struct ShellWrite {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub append: bool,
}

/// Ordered writes whose on-disk results still need to be verified.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ShellWritePlan {
    pub writes: Vec<ShellWrite>,
    pub complete: bool,
    pub expected_exit: i32,
}

pub(crate) fn literal_shell_writes(command: &str) -> ShellWritePlan {
    const MAX_SCRIPT_BYTES: usize = 64 * 1024;
    let mut plan = ShellWritePlan::default();
    if command.len() > MAX_SCRIPT_BYTES || command.as_bytes().contains(&0) {
        return plan;
    }
    let Some(tree) = parse_shell_tree(command) else {
        return plan;
    };
    let root = tree.root_node();
    let mut cursor = root.walk();
    if root.has_error()
        || root
            .children(&mut cursor)
            .any(|child| !child.is_named() && !matches!(child.kind(), ";" | "\n"))
    {
        return plan;
    }

    for statement in root.named_children(&mut cursor) {
        match statement.kind() {
            "comment" => {}
            "command" => {
                let Some(code) = exit_code(statement, command) else {
                    return plan;
                };
                plan.expected_exit = code;
                break;
            }
            "while_statement" if is_file_wait(statement, command) => {}
            "redirected_statement" => {
                let Some(write) = literal_stdout_redirect(statement, command) else {
                    return plan;
                };
                plan.writes.push(write);
            }
            // An unrecognized command can change cwd or redefine shell commands.
            _ => return plan,
        }
    }
    plan.complete = true;
    plan
}

fn literal_stdout_redirect(statement: Node<'_>, source: &str) -> Option<ShellWrite> {
    if statement.child_count() != 2 {
        return None;
    }
    let command = statement.child(0)?;
    let redirect = statement.child(1)?;
    if redirect.kind() != "file_redirect" || redirect.child_count() != 2 {
        return None;
    }
    let append = match redirect.child(0)?.kind() {
        ">" => false,
        ">>" => true,
        _ => return None,
    };
    let target = literal_argument(redirect.child_by_field_name("destination")?, source)?;
    if target.is_empty() || target.contains(['\r', '\n']) {
        return None;
    }

    let (name, args) = plain_command(command, source)?;
    let bytes = match name {
        "printf" => literal_printf(&args)?,
        "echo"
            if !args.first().is_some_and(|arg| arg.starts_with('-'))
                && args.iter().all(|arg| !arg.contains('\\')) =>
        {
            let mut bytes = args.join(" ").into_bytes();
            bytes.push(b'\n');
            bytes
        }
        _ => return None,
    };
    Some(ShellWrite {
        path: target.into(),
        bytes,
        append,
    })
}

fn plain_command<'a>(node: Node<'_>, source: &'a str) -> Option<(&'a str, Vec<String>)> {
    if node.kind() != "command" {
        return None;
    }
    let name = node_text(node.child_by_field_name("name")?, source);
    let args = get_argument_nodes(node);
    if node.named_child_count() != 1 + args.len() {
        return None;
    }
    let args = args
        .into_iter()
        .map(|node| literal_argument(node, source))
        .collect::<Option<Vec<_>>>()?;
    Some((name, args))
}

fn literal_argument(node: Node<'_>, source: &str) -> Option<String> {
    let text = node_text(node, source);
    let mut cursor = node.walk();
    let literal = match node.kind() {
        "raw_string" => true,
        "string" => node
            .named_children(&mut cursor)
            .all(|child| child.kind() == "string_content"),
        "word" | "number" => {
            node.named_child_count() == 0
                && !text.is_empty()
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.+/@%".contains(&byte))
        }
        _ => false,
    };
    literal.then(|| unquote_argument(node, source))
}

fn literal_printf(args: &[String]) -> Option<Vec<u8>> {
    let (format, values) = args.split_first()?;
    let newline = match format.as_str() {
        "%s" => false,
        "%s\\n" | "%s\n" => true,
        _ if values.is_empty() && !format.starts_with('-') => {
            return unescape_printf_literal(format);
        }
        _ => return None,
    };
    if newline && values.is_empty() {
        return Some(vec![b'\n']);
    }
    let mut bytes = Vec::new();
    for value in values {
        bytes.extend_from_slice(value.as_bytes());
        if newline {
            bytes.push(b'\n');
        }
    }
    Some(bytes)
}

fn unescape_printf_literal(format: &str) -> Option<Vec<u8>> {
    let mut input = format.bytes();
    let mut bytes = Vec::with_capacity(format.len());
    while let Some(byte) = input.next() {
        let byte = match byte {
            b'%' => match input.next()? {
                b'%' => b'%',
                _ => return None,
            },
            b'\\' => match input.next()? {
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                b'\\' => b'\\',
                _ => return None,
            },
            _ => byte,
        };
        bytes.push(byte);
    }
    Some(bytes)
}

fn exit_code(node: Node<'_>, source: &str) -> Option<i32> {
    let (name, args) = plain_command(node, source)?;
    match (name, args.as_slice()) {
        ("exit", []) => Some(0),
        ("exit", [code]) => code.parse::<u8>().ok().map(i32::from),
        _ => None,
    }
}

fn is_file_wait(node: Node<'_>, source: &str) -> bool {
    // An empty file-existence polling loop cannot introduce more write targets.
    let Some((condition, body)) = named_children_pair(node) else {
        return false;
    };
    if node.child(0).is_none_or(|node| node.kind() != "while")
        || condition.kind() != "test_command"
        || body.kind() != "do_group"
    {
        return false;
    }
    let Some(negation) = only_named_child(condition) else {
        return false;
    };
    if negation.kind() != "unary_expression"
        || negation.child(0).is_none_or(|node| node.kind() != "!")
    {
        return false;
    }
    let Some(test) = only_named_child(negation) else {
        return false;
    };
    let Some((operator, path)) = named_children_pair(test) else {
        return false;
    };
    test.kind() == "unary_expression"
        && operator.kind() == "test_operator"
        && node_text(operator, source) == "-f"
        && literal_argument(path, source).is_some_and(|path| !path.is_empty())
        && only_named_child(body).is_some_and(|node| {
            plain_command(node, source).is_some_and(|(name, args)| name == ":" && args.is_empty())
        })
}

fn named_children_pair(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if node.named_child_count() != 2 {
        return None;
    }
    Some((node.named_child(0)?, node.named_child(1)?))
}

fn only_named_child(node: Node<'_>) -> Option<Node<'_>> {
    if node.named_child_count() == 1 {
        node.named_child(0)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{literal_shell_writes, ShellWrite, ShellWritePlan};

    #[test]
    fn captures_literal_printf_targets_and_exact_bytes_in_order() {
        let plan = literal_shell_writes(
            "printf '%s\\n' 'fn second() {}' >> tracked.rs; \
             printf '%s\\n' 'fn new() {}' > 'shell only.rs'",
        );

        assert_eq!(
            plan,
            ShellWritePlan {
                complete: true,
                expected_exit: 0,
                writes: vec![
                    ShellWrite {
                        path: "tracked.rs".into(),
                        bytes: b"fn second() {}\n".to_vec(),
                        append: true,
                    },
                    ShellWrite {
                        path: "shell only.rs".into(),
                        bytes: b"fn new() {}\n".to_vec(),
                        append: false,
                    },
                ],
            }
        );
    }

    #[test]
    fn waits_and_exit_allow_only_reachable_literal_writes() {
        let plan = literal_shell_writes(
            r#"while [ ! -f "/tmp/go" ]; do :; done
               printf 'from bash\n' > late.rs
               exit 1
               printf unreachable > later.rs"#,
        );

        assert!(plan.complete);
        assert_eq!(plan.expected_exit, 1);
        assert_eq!(
            plan.writes,
            vec![ShellWrite {
                path: "late.rs".into(),
                bytes: b"from bash\n".to_vec(),
                append: false,
            }]
        );
    }

    #[test]
    fn matches_builtin_newlines_and_literal_percent_output() {
        for (input, expected) in [
            ("echo 'new line' > target", &b"new line\n"[..]),
            (
                "printf '%s\\n' first second > target",
                &b"first\nsecond\n"[..],
            ),
            ("printf '100%%\\tend' > target", &b"100%\tend"[..]),
        ] {
            let plan = literal_shell_writes(input);
            assert!(plan.complete, "{input}: {plan:?}");
            assert_eq!(plan.writes.len(), 1, "{input}: {plan:?}");
            assert_eq!(plan.writes[0].bytes, expected, "{input}: {plan:?}");
        }
    }

    #[test]
    fn stops_resolving_targets_after_unverified_shell_control() {
        let plan = literal_shell_writes("printf x > one; cd nested; printf y > two");
        assert!(!plan.complete);
        assert_eq!(plan.writes.len(), 1);
        assert_eq!(plan.writes[0].path, std::path::Path::new("one"));

        for input in [
            "while [ ! -f go ]; do cd child; sleep 0.02; done; printf x > target",
            "while [ ! -f go ]; do sleep 0.02; done; printf x > target",
            "true && printf x > target",
            "printf x > background & printf y > target",
            "printf x > target 2> err",
            "printf x 1> target",
            "printf x > a b",
            "printf x > ~/target",
            "printf x > *.rs",
            "printf x > \"$(echo x)\"",
            "printf x > 'a\nb'",
            "printf '%s' \"$TEXT\" > target",
            "printf '%d' 1 > target",
            "printf -v x hi > target",
            "echo -n x > target",
            "echo 'escaped\\nnewline' > target",
            "printf x >",
        ] {
            let plan = literal_shell_writes(input);
            assert!(!plan.complete, "{input}: {plan:?}");
            assert!(plan.writes.is_empty(), "{input}: {plan:?}");
        }
    }
}
