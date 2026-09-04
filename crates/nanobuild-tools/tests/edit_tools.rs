use std::fs;

use tokio_util::sync::CancellationToken;

use nanobuild_tools::implementations::search_replace::{SearchReplaceArgs, SearchReplaceTool};
use nanobuild_tools::implementations::write_file::{WriteFileArgs, WriteFileTool};
use nanobuild_tools::{
    mutation_intent_for, preview_summary, DiffLineKind, EditKind, MutationIntent, Tool, ToolBridge,
    ToolContext, ToolDisplayData, ToolRunResult,
};

fn ctx_at(dir: &tempfile::TempDir) -> ToolContext {
    ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
}

async fn run_search_replace(file: &str, old: &str, new: &str) -> ToolRunResult {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(file), format!("{old}\n")).unwrap();
    SearchReplaceTool
        .run(
            &ctx_at(&dir),
            SearchReplaceArgs {
                file_path: file.into(),
                old_string: old.into(),
                new_string: new.into(),
                replace_all: false,
            },
        )
        .await
}

async fn run_write_file(path: &str, content: &str) -> ToolRunResult {
    let dir = tempfile::tempdir().unwrap();
    WriteFileTool
        .run(
            &ctx_at(&dir),
            WriteFileArgs {
                path: path.into(),
                content: content.into(),
            },
        )
        .await
}

#[tokio::test]
async fn search_replace_display_has_update_hunks() {
    let result = run_search_replace("file.rs", "old", "new").await;
    let ToolDisplayData::Edit(display) = result.display.expect("edit display") else {
        panic!("expected edit display");
    };
    assert_eq!(display.path, "file.rs");
    assert_eq!(display.kind, EditKind::Update);
    assert!(display.additions >= 1);
    assert!(display.deletions >= 1);
    assert!(display.hunks.iter().any(|hunk| {
        hunk.lines
            .iter()
            .any(|line| line.kind == DiffLineKind::Delete)
            && hunk
                .lines
                .iter()
                .any(|line| line.kind == DiffLineKind::Insert)
    }));
    assert_eq!(result.prompt_text, "updated file.rs");
}

#[tokio::test]
async fn write_file_create_has_preview_not_fake_diff() {
    let result = run_write_file("new.rs", "fn main() {}\n").await;
    let ToolDisplayData::Edit(display) = result.display.expect("edit display") else {
        panic!("expected edit display");
    };
    assert_eq!(display.kind, EditKind::Create);
    assert_eq!(display.line_count, Some(1));
    assert!(display.hunks.is_empty());
    assert_eq!(display.preview.as_deref(), Some("fn main() {}\n"));
    assert_eq!(result.prompt_text, "wrote 1 lines to new.rs");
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

#[test]
fn search_replace_args_accept_string_replace_all() {
    let args: SearchReplaceArgs = serde_json::from_value(serde_json::json!({
        "file_path": "a.rs",
        "old_string": "a",
        "new_string": "b",
        "replace_all": "true"
    }))
    .unwrap();
    assert!(args.replace_all);
}

#[tokio::test]
async fn preview_and_execution_share_lenient_replace_all_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rep.txt");
    fs::write(&path, "a a a").unwrap();
    let args = serde_json::json!({
        "file_path": "rep.txt",
        "old_string": "a",
        "new_string": "b",
        "replace_all": "true"
    });

    let summary = preview_summary(&ctx_at(&dir), "search_replace", &args).await;
    assert!(
        summary.contains("-a a a") && summary.contains("+b b b"),
        "preview must show the same replace-all operation that will execute: {summary}"
    );

    let result = ToolBridge::mvp()
        .call(ctx_at(&dir), "search_replace", args, "c1")
        .await;
    assert!(result.ok, "{}", result.prompt_text);
    assert_eq!(fs::read_to_string(path).unwrap(), "b b b");
}

#[tokio::test]
async fn preview_empty_old_string_does_not_invent_a_diff() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("keep.txt"), "original\n").unwrap();
    let summary = preview_summary(
        &ctx_at(&dir),
        "search_replace",
        &serde_json::json!({
            "file_path": "keep.txt",
            "old_string": "",
            "new_string": "nope"
        }),
    )
    .await;
    assert!(
        summary.contains("old_string") && !summary.contains("+++"),
        "preview must not show a fake whole-file diff: {summary}"
    );
}

#[tokio::test]
async fn preview_multiple_matches_without_replace_all_does_not_invent_a_diff() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("rep.txt"), "a a a").unwrap();
    let summary = preview_summary(
        &ctx_at(&dir),
        "search_replace",
        &serde_json::json!({
            "file_path": "rep.txt",
            "old_string": "a",
            "new_string": "b",
            "replace_all": false
        }),
    )
    .await;
    assert!(
        summary.contains("matched") && !summary.contains("+++"),
        "preview must match run() rejection: {summary}"
    );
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

#[test]
fn mutation_intent_covers_create_and_modify() {
    let cwd = std::path::Path::new("/tmp");
    assert!(matches!(
        mutation_intent_for(cwd, "write_file", &serde_json::json!({"path": "a.txt"})),
        Some(MutationIntent::Write { raw_path }) if raw_path == "a.txt"
    ));
    assert!(matches!(
        mutation_intent_for(
            cwd,
            "search_replace",
            &serde_json::json!({"file_path": "b.txt"})
        ),
        Some(MutationIntent::Write { raw_path }) if raw_path == "b.txt"
    ));
    assert!(
        mutation_intent_for(cwd, "delete_file", &serde_json::json!({"path": "c.txt"})).is_none()
    );
    assert!(mutation_intent_for(
        cwd,
        "read_file",
        &serde_json::json!({"target_file": "a.txt"})
    )
    .is_none());
    assert!(mutation_intent_for(cwd, "grep", &serde_json::json!({"pattern": "x"})).is_none());
    assert!(mutation_intent_for(
        cwd,
        "list_dir",
        &serde_json::json!({"target_directory": "."})
    )
    .is_none());
}
