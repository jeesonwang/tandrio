use std::fs;

use tokio_util::sync::CancellationToken;

use nanobuild_tools::implementations::search_replace::{SearchReplaceArgs, SearchReplaceTool};
use nanobuild_tools::implementations::write_file::{WriteFileArgs, WriteFileTool};
use nanobuild_tools::{Tool, ToolContext};

fn ctx_at(dir: &tempfile::TempDir) -> ToolContext {
    ToolContext {
        cwd: dir.path().to_path_buf(),
        cancel: CancellationToken::new(),
    }
}

#[tokio::test]
async fn write_file_creates_nested_path() {
    let dir = tempfile::tempdir().unwrap();
    let rel = "tmp/a/b.txt";
    let content = "hello nested\n";

    let out = WriteFileTool
        .run(
            &ctx_at(&dir),
            WriteFileArgs {
                path: rel.into(),
                content: content.into(),
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    let written = fs::read_to_string(dir.path().join(rel)).unwrap();
    assert_eq!(written, content);
    assert!(
        out.summary.contains(rel) && out.summary.contains("lines"),
        "summary={}",
        out.summary
    );
}

#[tokio::test]
async fn search_replace_hits_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    fs::write(&path, "hello world\n").unwrap();

    let out = SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: "note.txt".into(),
                old_string: "hello world".into(),
                new_string: "hello rust".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert_eq!(fs::read_to_string(&path).unwrap(), "hello rust\n");
}

#[tokio::test]
async fn search_replace_replace_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rep.txt");
    fs::write(&path, "a a a").unwrap();

    let out = SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: "rep.txt".into(),
                old_string: "a".into(),
                new_string: "b".into(),
                replace_all: true,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert_eq!(fs::read_to_string(&path).unwrap(), "b b b");
}

#[tokio::test]
async fn empty_old_string_does_not_change_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keep.txt");
    fs::write(&path, "original\n").unwrap();
    let before = fs::read_to_string(&path).unwrap();

    let out = SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: "keep.txt".into(),
                old_string: "".into(),
                new_string: "nope".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(!out.ok);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn missing_old_string_does_not_change_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keep.txt");
    fs::write(&path, "original\n").unwrap();
    let before = fs::read_to_string(&path).unwrap();

    let out = SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: "keep.txt".into(),
                old_string: "zzz".into(),
                new_string: "nope".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(!out.ok);
    assert_eq!(fs::read_to_string(&path).unwrap(), before);
}

#[tokio::test]
async fn summary_contains_unified_diff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("diff.txt");
    fs::write(&path, "hello world\n").unwrap();

    let out = SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: "diff.txt".into(),
                old_string: "hello world".into(),
                new_string: "hello rust".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(out.ok, "{}", out.prompt_text);
    assert!(out.summary.contains("---"), "summary={}", out.summary);
    assert!(out.summary.contains("+++"), "summary={}", out.summary);
}
