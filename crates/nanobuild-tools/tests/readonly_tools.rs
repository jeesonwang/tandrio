use std::fs;
use std::io::Write;
use std::path::Path;

use tokio_util::sync::CancellationToken;

use nanobuild_tools::implementations::grep::{GrepArgs, GrepTool};
use nanobuild_tools::implementations::list_dir::{ListDirArgs, ListDirTool};
use nanobuild_tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
use nanobuild_tools::{Tool, ToolContext};

fn ctx_at(dir: &tempfile::TempDir) -> ToolContext {
    ToolContext {
        cwd: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
        output: None,
    }
}

fn write_numbered_lines(path: &Path, n: usize) {
    let mut file = fs::File::create(path).unwrap();
    for i in 1..=n {
        writeln!(file, "line-{i}").unwrap();
    }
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
                target_file: "notes.txt".into(),
                offset: Some(5),
                limit: Some(3),
            },
        )
        .await;
    assert!(out.ok);
    let lines: Vec<&str> = out.prompt_text.lines().collect();
    assert_eq!(lines, ["5|line-5", "6|line-6", "7|line-7"]);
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
                target_file: "tail.txt".into(),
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
        "target_file": "a.rs",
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
                target_file: "big.txt".into(),
                offset: None,
                limit: None,
            },
        )
        .await;
    assert!(out.ok);
    let lines: Vec<&str> = out.prompt_text.lines().collect();
    assert_eq!(lines.len(), 1000);
    assert_eq!(lines[0], "1|line-1");
    assert_eq!(lines[999], "1000|line-1000");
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
                target_directory: ".".into(),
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
                target_directory: ".".into(),
            },
        )
        .await;
    assert!(out.ok);
    assert!(
        out.prompt_text.contains("truncated"),
        "expected truncation note: {}",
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
                target_directory: ".".into(),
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
                path: None,
                glob: None,
            },
        )
        .await;
    assert!(out.ok);
    assert!(
        out.prompt_text.contains("src/a.rs"),
        "expected hit in src/a.rs: {}",
        out.prompt_text
    );
}

#[tokio::test]
async fn grep_caps_hits_at_100_and_notes_truncated() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..120 {
        fs::write(dir.path().join(format!("hit-{i:03}.txt")), "needle\n").unwrap();
    }

    let out = GrepTool
        .run(
            &ctx_at(&dir),
            GrepArgs {
                pattern: "needle".into(),
                path: None,
                glob: None,
            },
        )
        .await;
    assert!(out.ok);
    let hits: Vec<&str> = out
        .prompt_text
        .lines()
        .filter(|line| !line.is_empty() && !line.contains("truncated"))
        .collect();
    assert!(hits.len() <= 100, "got {} hits: {hits:?}", hits.len());
    assert_eq!(hits.len(), 100);
    assert!(
        out.prompt_text.contains("truncated"),
        "expected truncation note: {}",
        out.prompt_text
    );
}

#[test]
fn grep_and_list_dir_sources_do_not_spawn_shell() {
    let grep = include_str!("../src/implementations/grep.rs");
    let list = include_str!("../src/implementations/list_dir.rs");
    assert!(!grep.contains("Command::new"));
    assert!(!list.contains("Command::new"));
    assert!(!grep.contains("std::process"));
    assert!(!list.contains("std::process"));
}
