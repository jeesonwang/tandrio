use std::fs;
use std::io::Write;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use tools::implementations::grep::{GrepArgs, GrepTool};
use tools::implementations::list_dir::{ListDirArgs, ListDirTool};
use tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
use tools::{
    preview_summary, ListRow, SearchLineKind, Tool, ToolContext, ToolDisplayData, ToolRunResult,
};

fn ctx_at(dir: &tempfile::TempDir) -> ToolContext {
    ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
}

fn require_rg(out: &tools::ToolRunResult) {
    assert!(
        !out.prompt_text.contains("rg not found"),
        "{}",
        out.prompt_text
    );
}

fn write_numbered_lines(path: &Path, n: usize) {
    let mut file = fs::File::create(path).unwrap();
    for i in 1..=n {
        writeln!(file, "line-{i}").unwrap();
    }
}

#[tokio::test]
async fn read_preview_hides_workspace_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let absolute = dir.path().join("src/main.rs");

    let summary = preview_summary(
        &ctx_at(&dir),
        "read_file",
        &serde_json::json!({ "file_path": absolute }),
    )
    .await;

    assert_eq!(summary, "src/main.rs");
}

#[tokio::test]
async fn grep_preview_is_human_readable() {
    let dir = tempfile::tempdir().unwrap();
    let absolute = dir.path().join("src");

    let summary = preview_summary(
        &ctx_at(&dir),
        "grep",
        &serde_json::json!({ "pattern": "fn rgb", "path": absolute }),
    )
    .await;

    assert_eq!(summary, r#""fn rgb" in src"#);
}

#[tokio::test]
async fn read_file_offset_and_limit_use_original_line_numbers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    write_numbered_lines(&path, 20);

    let out = ReadFileTool
        .run(
            &ctx_at(&dir),
            ReadFileArgs {
                file_path: "notes.txt".into(),
                offset: Some(5),
                limit: Some(3),
            },
        )
        .await;
    assert!(out.ok);
    let lines: Vec<&str> = out.prompt_text.lines().collect();
    assert_eq!(
        lines,
        [
            "5|line-5",
            "6|line-6",
            "7|line-7",
            "[13 more lines in file. Use offset=8 to continue.]"
        ]
    );
}

#[tokio::test]
async fn read_file_result_summary_hides_workspace_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("notes.txt");
    fs::write(&path, "hello\n").unwrap();

    let out = ReadFileTool
        .run(
            &ctx_at(&dir),
            ReadFileArgs {
                file_path: path.to_string_lossy().into_owned(),
                offset: None,
                limit: None,
            },
        )
        .await;

    assert!(out.ok);
    assert_eq!(out.summary, "notes.txt (1-1 of 1)");
    assert_eq!(out.prompt_text, "1|hello");
}

#[tokio::test]
async fn read_file_negative_offset_counts_from_end() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tail.txt");
    write_numbered_lines(&path, 10);

    let out = ReadFileTool
        .run(
            &ctx_at(&dir),
            ReadFileArgs {
                file_path: "tail.txt".into(),
                offset: Some(-2),
                limit: None,
            },
        )
        .await;
    assert!(out.ok);
    let lines: Vec<&str> = out.prompt_text.lines().collect();
    assert_eq!(lines, ["9|line-9", "10|line-10"]);
}

#[test]
fn read_file_args_accept_string_offset_and_limit() {
    let args: ReadFileArgs = serde_json::from_value(serde_json::json!({
        "file_path": "a.rs",
        "offset": "5",
        "limit": "3"
    }))
    .unwrap();
    assert_eq!(args.offset, Some(5));
    assert_eq!(args.limit, Some(3));
}

#[tokio::test]
async fn read_file_defaults_to_1000_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.txt");
    write_numbered_lines(&path, 1200);

    let out = ReadFileTool
        .run(
            &ctx_at(&dir),
            ReadFileArgs {
                file_path: "big.txt".into(),
                offset: None,
                limit: None,
            },
        )
        .await;
    assert!(out.ok);
    let lines: Vec<&str> = out.prompt_text.lines().collect();
    assert_eq!(lines.len(), 1001);
    assert_eq!(lines[0], "1|line-1");
    assert_eq!(lines[999], "1000|line-1000");
    assert_eq!(
        lines[1000],
        "[Showing lines 1-1000 of 1200. Use offset=1001 to continue.]"
    );
}

#[tokio::test]
async fn list_dir_skips_gitignore_and_does_not_expand_git() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::create_dir_all(dir.path().join("target")).unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::write(
        dir.path().join("src/a.rs"),
        "fn main() { println!(\"Hello\"); }\n",
    )
    .unwrap();
    fs::write(dir.path().join("target/debug.o"), "obj").unwrap();
    fs::write(dir.path().join(".gitignore"), "target/\n").unwrap();
    fs::write(dir.path().join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let out = ListDirTool
        .run(
            &ctx_at(&dir),
            ListDirArgs {
                file_path: ".".into(),
                limit: None,
            },
        )
        .await;
    assert!(out.ok);
    assert!(out.prompt_text.contains("src"), "{}", out.prompt_text);
    assert!(
        !out.prompt_text.contains("debug.o"),
        "gitignored target/ should be omitted: {}",
        out.prompt_text
    );
    assert!(
        !out.prompt_text.contains("HEAD"),
        ".git must not be expanded: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn list_dir_result_summary_hides_workspace_prefix() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("main.rs"), "fn main() {}\n").unwrap();

    let out = ListDirTool
        .run(
            &ctx_at(&dir),
            ListDirArgs {
                file_path: src.to_string_lossy().into_owned(),
                limit: None,
            },
        )
        .await;

    assert!(out.ok);
    assert_eq!(out.summary, "src (1 entry)");
}

#[tokio::test]
async fn list_dir_truncates_when_output_exceeds_budget() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..300 {
        fs::write(
            dir.path()
                .join(format!("file_{i:03}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.txt")),
            "x",
        )
        .unwrap();
    }

    let out = ListDirTool
        .run(
            &ctx_at(&dir),
            ListDirArgs {
                file_path: ".".into(),
                limit: None,
            },
        )
        .await;
    assert!(out.ok);
    assert!(
        out.prompt_text.contains("too large to list fully")
            || out.prompt_text.contains("subtree")
            || out.prompt_text.contains("..."),
        "expected truncation or summary: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn list_dir_does_not_follow_symlink_directories() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("a")).unwrap();
    fs::write(dir.path().join("file.txt"), "x").unwrap();
    std::os::unix::fs::symlink(dir.path(), dir.path().join("a/back")).unwrap();

    let out = ListDirTool
        .run(
            &ctx_at(&dir),
            ListDirArgs {
                file_path: ".".into(),
                limit: None,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(
        !out.prompt_text.contains("a/back/a"),
        "symlink dirs must be leaves, got: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn grep_searches_cwd_when_path_omitted() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(
        dir.path().join("src/a.rs"),
        "fn main() { println!(\"Hello\"); }\n",
    )
    .unwrap();

    let out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "Hello".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(out.ok);
    require_rg(&out);
    assert!(
        out.prompt_text.contains("src/a.rs"),
        "expected hit in src/a.rs: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn grep_caps_hits_at_default_head_limit_and_notes_truncated() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..250 {
        fs::write(dir.path().join(format!("hit-{i:03}.txt")), "needle\n").unwrap();
    }

    let out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "needle".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    require_rg(&out);
    assert!(
        out.prompt_text.contains("at least") || out.summary.contains("truncated"),
        "expected truncation note: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn grep_supports_case_insensitive_and_glob() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.rs"), "HelloWorld\n").unwrap();
    fs::write(dir.path().join("b.txt"), "HelloWorld\n").unwrap();
    let out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "helloworld".into(),
                case_insensitive: true,
                glob: Some("*.rs".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    require_rg(&out);
    assert!(out.prompt_text.contains("a.rs"), "{}", out.prompt_text);
    assert!(!out.prompt_text.contains("b.txt"), "{}", out.prompt_text);
}

#[tokio::test]
async fn grep_supports_context_type_multiline_and_head_limit_cap() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ctx.rs"), "aaa\nneedle\nbbb\nfoo\nbar\n").unwrap();
    fs::write(dir.path().join("other.py"), "needle\n").unwrap();
    let ctx_out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "needle".into(),
                path: Some("ctx.rs".into()),
                context: Some(1),
                ..Default::default()
            },
        )
        .await;
    require_rg(&ctx_out);
    assert!(ctx_out.ok, "{}", ctx_out.prompt_text);
    assert!(
        ctx_out.prompt_text.contains("aaa"),
        "{}",
        ctx_out.prompt_text
    );
    assert!(
        ctx_out.prompt_text.contains("bbb"),
        "{}",
        ctx_out.prompt_text
    );

    let typed = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "needle".into(),
                r#type: Some("rust".into()),
                ..Default::default()
            },
        )
        .await;
    require_rg(&typed);
    assert!(typed.ok, "{}", typed.prompt_text);
    assert!(
        typed.prompt_text.contains("ctx.rs"),
        "{}",
        typed.prompt_text
    );
    assert!(
        !typed.prompt_text.contains("other.py"),
        "{}",
        typed.prompt_text
    );

    let multi = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "foo\nbar".into(),
                path: Some("ctx.rs".into()),
                multiline: true,
                ..Default::default()
            },
        )
        .await;
    require_rg(&multi);
    assert!(multi.ok, "{}", multi.prompt_text);
    assert!(
        multi.prompt_text.contains("foo") || multi.prompt_text.contains("bar"),
        "{}",
        multi.prompt_text
    );

    let mut many = String::new();
    for _ in 0..2100 {
        many.push_str("h\n");
    }
    fs::write(dir.path().join("many.rs"), many).unwrap();
    let capped = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "^h$".into(),
                path: Some("many.rs".into()),
                head_limit: Some(5000),
                ..Default::default()
            },
        )
        .await;
    require_rg(&capped);
    assert!(capped.ok, "{}", capped.prompt_text);
    assert!(
        capped.prompt_text.len() <= tools::MAX_DISPLAY_BYTES,
        "{}",
        capped.prompt_text.len()
    );
    assert!(
        capped.prompt_text.contains("at least") || capped.summary.contains("truncated"),
        "{}",
        capped.prompt_text
    );
    assert!(
        capped
            .prompt_text
            .contains("[Output capped at 2000 matches. Narrow pattern, path, or glob.]"),
        "{}",
        capped.prompt_text
    );
    let match_lines = capped
        .prompt_text
        .lines()
        .skip(1)
        .filter(|line| {
            let trimmed = line.trim_start();
            let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
            digits > 0 && trimmed.as_bytes().get(digits) == Some(&b':')
        })
        .count();
    assert!(
        match_lines <= 2000,
        "head_limit cap 2000 matches, got {match_lines}: {}",
        capped.prompt_text.lines().count()
    );

    let mut byte_heavy = String::new();
    for i in 0..400 {
        byte_heavy.push_str(&format!("hit-{i} {}\n", "y".repeat(80)));
    }
    fs::write(dir.path().join("byte_heavy.rs"), byte_heavy).unwrap();
    let byte_capped = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "hit-".into(),
                path: Some("byte_heavy.rs".into()),
                head_limit: Some(400),
                ..Default::default()
            },
        )
        .await;
    require_rg(&byte_capped);
    assert!(byte_capped.ok, "{}", byte_capped.prompt_text);
    assert!(
        byte_capped.prompt_text.len() <= tools::MAX_DISPLAY_BYTES,
        "{}",
        byte_capped.prompt_text.len()
    );
    assert!(
        byte_capped
            .prompt_text
            .contains("Output truncated at 16KB limit"),
        "{}",
        byte_capped.prompt_text
    );

    fs::write(
        dir.path().join("long.rs"),
        format!("needle {}\n", "x".repeat(1200)),
    )
    .unwrap();
    let long_out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "needle".into(),
                path: Some("long.rs".into()),
                ..Default::default()
            },
        )
        .await;
    require_rg(&long_out);
    assert!(long_out.ok, "{}", long_out.prompt_text);
    assert!(
        long_out.prompt_text.contains(
            "[Some lines exceeded 1000 chars and were truncated. Inspect the source if file access is available.]"
        ),
        "{}",
        long_out.prompt_text
    );
}

#[test]
fn list_dir_source_does_not_spawn_shell() {
    let list = include_str!("../../src/implementations/list_dir.rs");
    assert!(!list.contains("Command::new"));
    assert!(!list.contains("std::process"));
}

mod structured_display {
    use super::*;

    async fn grep_two_files(pattern: &str) -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), format!("hello {pattern} world\n")).unwrap();
        fs::write(dir.path().join("b.rs"), format!("foo {pattern} bar\n")).unwrap();
        let result = GrepTool
            .run(
                &ctx_at(&dir),
                GrepArgs {
                    pattern: pattern.into(),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        result
    }

    async fn list_nested_and_large_dir() -> ToolRunResult {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "fn main() {}\n").unwrap();
        for i in 0..300 {
            fs::write(
                dir.path()
                    .join(format!("file_{i:03}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.txt")),
                "x",
            )
            .unwrap();
        }
        ListDirTool
            .run(
                &ctx_at(&dir),
                ListDirArgs {
                    file_path: ".".into(),
                    limit: None,
                },
            )
            .await
    }

    #[tokio::test]
    async fn grep_display_groups_files_and_computes_match_ranges() {
        let result = grep_two_files("needle").await;
        let ToolDisplayData::Search(display) = result.display.expect("search display") else {
            panic!("expected search display");
        };
        assert_eq!(display.groups.len(), 2);
        assert!(display.groups.iter().all(|group| !group.path.is_empty()));
        let match_line = display
            .groups
            .iter()
            .flat_map(|g| &g.lines)
            .find(|line| line.kind == SearchLineKind::Match)
            .unwrap();
        assert!(match_line.line_number >= 1);
        assert!(!match_line.matched_ranges.is_empty());
        let span = &match_line.matched_ranges[0];
        assert_eq!(&match_line.text[span.clone()], "needle");
    }

    #[tokio::test]
    async fn grep_date_prefixed_heading_stays_a_path() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("2026-09-03-note.md"),
            "alpha\nbeta\nneedle here\n",
        )
        .unwrap();
        fs::write(dir.path().join("plain.rs"), "needle also\n").unwrap();
        let result = GrepTool
            .run(
                &ctx_at(&dir),
                GrepArgs {
                    pattern: "needle".into(),
                    ..Default::default()
                },
            )
            .await;
        require_rg(&result);
        let ToolDisplayData::Search(display) = result.display.expect("search display") else {
            panic!("expected search display");
        };
        let dated = display
            .groups
            .iter()
            .find(|group| group.path.contains("2026-09-03-note.md"))
            .expect("date-prefixed file should be a search group path");
        assert!(!dated.path.is_empty());
        assert_ne!(dated.path, "09-03-note.md");
        let match_line = dated
            .lines
            .iter()
            .find(|line| line.kind == SearchLineKind::Match)
            .expect("match line");
        assert_eq!(match_line.line_number, 3);
        assert_ne!(match_line.line_number, 2026);
        assert!(display
            .groups
            .iter()
            .any(|group| group.path.contains("plain.rs")));
    }

    #[tokio::test]
    async fn list_dir_display_rows_match_budget_expand_visible_output() {
        let result = list_nested_and_large_dir().await;
        let ToolDisplayData::List(display) = result.display.expect("list display") else {
            panic!("expected list display");
        };
        assert!(display
            .rows
            .iter()
            .any(|row| matches!(row, ListRow::Directory { .. } | ListRow::File { .. })));
        assert_eq!(
            display
                .rows
                .iter()
                .any(|row| matches!(row, ListRow::Summary { .. } | ListRow::Notice { .. })),
            display.truncated
                || result.prompt_text.contains("too large to list fully")
                || result.summary.contains("truncated")
        );
        for row in &display.rows {
            match row {
                ListRow::File { path, .. } | ListRow::Directory { path, .. } => {
                    assert!(
                        result.prompt_text.contains(path),
                        "display row {path} is not in prompt_text: {}",
                        result.prompt_text
                    );
                }
                _ => {}
            }
        }
    }
}
