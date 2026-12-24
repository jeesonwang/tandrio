use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use tools::implementations::edit_file::{EditFileArgs, EditFileTool};
use tools::implementations::write_file::{WriteFileArgs, WriteFileTool};
use tools::{
    inject_write_fault, mutation_intent_for, preview_summary, BashEnforcement, DiffLineKind,
    EditKind, FileChangeObserver, FileChangeToken, MutationIntent, PermissionPolicy,
    PermissionRule, ReadGuardPhase, ReadPathGuard, RuleAction, RuleTool, SessionPolicy, Tool,
    ToolBridge, ToolContext, ToolDisplayData, ToolRunResult, WritePathGuard,
};

fn ctx_at(dir: &tempfile::TempDir) -> ToolContext {
    ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
}

#[tokio::test]
async fn edit_file_registry_preserves_exact_replacement_contract() {
    let bridge = ToolBridge::mvp();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    for (source, old, new, replace_all, expected, error) in [
        (
            "hello world\n",
            "world",
            "rust",
            false,
            "hello rust\n",
            None,
        ),
        ("a a a", "a", "b", true, "b b b", None),
        ("a a a", "a", "b", false, "a a a", Some("matched 3 times")),
        (
            "  hello\n",
            " hello ",
            "new",
            false,
            "  hello\n",
            Some("not found"),
        ),
        (
            "original\n",
            "missing",
            "new",
            false,
            "original\n",
            Some("not found"),
        ),
        (
            "original\n",
            "",
            "new",
            false,
            "original\n",
            Some("must not be empty"),
        ),
    ] {
        fs::write(&path, source).unwrap();
        let out = bridge
            .call(
                ctx_at(&dir),
                "edit_file",
                serde_json::json!({
                    "file_path": "note.txt",
                    "old_string": old,
                    "new_string": new,
                    "replace_all": replace_all,
                }),
                "edit-contract",
            )
            .await;
        assert_eq!(out.ok, error.is_none(), "{}", out.prompt_text);
        if let Some(error) = error {
            assert!(out.prompt_text.contains(error), "{}", out.prompt_text);
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
}

async fn run_edit_file(file: &str, old: &str, new: &str) -> ToolRunResult {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join(file), format!("{old}\n")).unwrap();
    EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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
                file_path: path.into(),
                content: content.into(),
            },
        )
        .await
}

#[tokio::test]
async fn edit_file_display_has_update_hunks() {
    let result = run_edit_file("file.rs", "old", "new").await;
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
                file_path: rel.into(),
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
async fn edit_file_hits_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    fs::write(&path, "hello world\n").unwrap();

    let out = EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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
async fn edit_file_replace_all() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rep.txt");
    fs::write(&path, "a a a").unwrap();

    let out = EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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

    let out = EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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

    let out = EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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
fn edit_file_args_accept_string_replace_all() {
    let args: EditFileArgs = serde_json::from_value(serde_json::json!({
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

    let summary = preview_summary(&ctx_at(&dir), "edit_file", &args).await;
    assert!(
        summary.contains("-a a a") && summary.contains("+b b b"),
        "preview must show the same replace-all operation that will execute: {summary}"
    );

    let result = ToolBridge::mvp()
        .call(ctx_at(&dir), "edit_file", args, "c1")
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
        "edit_file",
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
        "edit_file",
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

    let out = EditFileTool
        .run(
            &ctx_at(&dir),
            EditFileArgs {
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

#[derive(Clone)]
struct ObservedWrite {
    path: PathBuf,
    write_ok: bool,
    bytes: Vec<u8>,
}

struct BeforeImage {
    path: PathBuf,
    bytes: Option<Vec<u8>>,
}

struct RecordingObserver {
    before: Mutex<HashMap<u64, BeforeImage>>,
    records: Mutex<Vec<ObservedWrite>>,
    calls: AtomicUsize,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            before: Mutex::new(HashMap::new()),
            records: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
        })
    }

    fn records(&self) -> Vec<ObservedWrite> {
        self.records.lock().expect("records").clone()
    }
}

#[async_trait]
impl FileChangeObserver for RecordingObserver {
    async fn before_write(&self, _ctx: &ToolContext, path: &Path) -> Option<FileChangeToken> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let token = FileChangeToken::fresh();
        let bytes = fs::read(path).ok();
        self.before.lock().expect("before").insert(
            token.raw(),
            BeforeImage {
                path: path.to_path_buf(),
                bytes,
            },
        );
        Some(token)
    }

    async fn after_write(&self, _ctx: &ToolContext, token: FileChangeToken, write_ok: bool) {
        let Some(before) = self.before.lock().expect("before").remove(&token.raw()) else {
            return;
        };
        let after = fs::read(&before.path).ok();
        if before.bytes == after {
            return;
        }
        let Some(bytes) = after else {
            return;
        };
        self.records.lock().expect("records").push(ObservedWrite {
            path: before.path,
            write_ok,
            bytes,
        });
    }
}

struct SilentFailure {
    calls: AtomicUsize,
}

#[async_trait]
impl FileChangeObserver for SilentFailure {
    async fn before_write(&self, _ctx: &ToolContext, _path: &Path) -> Option<FileChangeToken> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        None
    }

    async fn after_write(&self, _ctx: &ToolContext, _token: FileChangeToken, _write_ok: bool) {}
}

struct PanicAfter {
    saw_before: AtomicBool,
}

#[async_trait]
impl FileChangeObserver for PanicAfter {
    async fn before_write(&self, _ctx: &ToolContext, _path: &Path) -> Option<FileChangeToken> {
        self.saw_before.store(true, Ordering::SeqCst);
        Some(FileChangeToken::fresh())
    }

    async fn after_write(&self, _ctx: &ToolContext, _token: FileChangeToken, _write_ok: bool) {
        panic!("observer failed");
    }
}

fn ctx_with(dir: &Path, observer: Arc<dyn FileChangeObserver>) -> ToolContext {
    ToolContext::new(dir.to_path_buf(), CancellationToken::new()).with_changes(observer)
}

fn boundary_ctx(dir: &Path, observer: Option<Arc<dyn FileChangeObserver>>) -> ToolContext {
    let session = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let mut ctx = ToolContext::new(dir.to_path_buf(), CancellationToken::new()).with_guards(
        None,
        Some(WritePathGuard::from_policy(&session, dir.to_path_buf())),
    );
    if let Some(observer) = observer {
        ctx = ctx.with_changes(observer);
    }
    ctx
}

fn read_policy_ctx(dir: &Path, action: RuleAction) -> ToolContext {
    let session = SessionPolicy {
        policy: PermissionPolicy::compile(&[PermissionRule {
            action,
            tool: RuleTool::Read,
            pattern: Some("**/*".into()),
        }])
        .unwrap(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    ToolContext::new(dir.to_path_buf(), CancellationToken::new())
        .with_read_phase(ReadGuardPhase::Preview)
        .with_guards(
            Some(ReadPathGuard::from_policy(&session, dir.to_path_buf())),
            Some(WritePathGuard::from_policy(&session, dir.to_path_buf())),
        )
}

#[tokio::test]
async fn protected_writes_keep_prior_existence_unknown() {
    let mut displays = Vec::new();
    for existed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note");
        if existed {
            fs::write(&target, "previous").unwrap();
        }
        let result = WriteFileTool
            .run(
                &read_policy_ctx(dir.path(), RuleAction::Deny),
                WriteFileArgs {
                    file_path: "note".into(),
                    content: "replacement".into(),
                },
            )
            .await;
        assert!(result.ok);
        assert_eq!(result.prompt_text, "wrote 1 lines to note");
        assert_eq!(fs::read_to_string(target).unwrap(), "replacement");
        displays.push(serde_json::to_value(result.display.unwrap()).unwrap());
    }
    assert_eq!(displays[0], displays[1]);
    assert_eq!(displays[0]["data"]["prior_existence_unknown"], true);
    assert_eq!(displays[0]["data"]["preview"], "replacement");
}

#[tokio::test]
async fn edit_display_prior_existence_is_compatible_with_legacy_records() {
    // This is the complete previous EditDisplay wire schema.
    #[derive(serde::Deserialize, serde::Serialize)]
    struct LegacyEditDisplay {
        path: String,
        kind: EditKind,
        hunks: Vec<tools::DiffHunk>,
        additions: usize,
        deletions: usize,
        line_count: Option<usize>,
        preview: Option<String>,
    }

    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_at(&dir);
    for (context, kind, unknown) in [
        (&ctx, EditKind::Create, false),
        (&ctx, EditKind::Update, false),
        (
            &read_policy_ctx(dir.path(), RuleAction::Deny),
            EditKind::Update,
            true,
        ),
    ] {
        let result = WriteFileTool
            .run(
                context,
                WriteFileArgs {
                    file_path: "file".into(),
                    content: "text".into(),
                },
            )
            .await;
        assert!(result.ok);
        let Some(ToolDisplayData::Edit(edit)) = result.display else {
            panic!("missing write result display");
        };
        let wire = serde_json::to_value(edit).unwrap();
        let legacy: LegacyEditDisplay = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(legacy.kind, kind);
        let old_wire = serde_json::to_value(legacy).unwrap();
        let decoded: tools::EditDisplay = serde_json::from_value(old_wire.clone()).unwrap();
        assert!(!decoded.prior_existence_unknown);
        assert_eq!(decoded.kind, kind);
        let mut expected = old_wire;
        if unknown {
            expected["prior_existence_unknown"] = true.into();
        }
        assert_eq!(wire, expected);
    }
}

#[tokio::test]
async fn changes_observer_records_only_confirmed_writes() {
    let dir = tempfile::tempdir().unwrap();
    let observer = RecordingObserver::new();
    let ctx = ctx_with(dir.path(), observer.clone());
    let created = WriteFileTool
        .run(
            &ctx,
            WriteFileArgs {
                file_path: "created.txt".into(),
                content: "created\n".into(),
            },
        )
        .await;
    assert!(created.ok, "{}", created.prompt_text);
    let records = observer.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].path.ends_with("created.txt"));
    assert!(records[0].write_ok);
    assert_eq!(records[0].bytes, b"created\n");

    fs::write(dir.path().join("note.txt"), "hello world\n").unwrap();
    let replaced = EditFileTool
        .run(
            &ctx,
            EditFileArgs {
                file_path: "note.txt".into(),
                old_string: "hello world".into(),
                new_string: "hello rust".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(replaced.ok, "{}", replaced.prompt_text);
    assert_eq!(observer.records().len(), 2);
    assert_eq!(observer.records()[1].bytes, b"hello rust\n");

    let same = WriteFileTool
        .run(
            &ctx,
            WriteFileArgs {
                file_path: "created.txt".into(),
                content: "created\n".into(),
            },
        )
        .await;
    assert!(same.ok, "{}", same.prompt_text);
    assert_eq!(
        observer.records().len(),
        2,
        "identical bytes are not a change"
    );
    assert!(observer.calls.load(Ordering::SeqCst) >= 3);

    let missing = EditFileTool
        .run(
            &ctx,
            EditFileArgs {
                file_path: "note.txt".into(),
                old_string: "absent".into(),
                new_string: "nope".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(!missing.ok);
    assert_eq!(
        fs::read(dir.path().join("note.txt")).unwrap(),
        b"hello rust\n"
    );
    assert_eq!(observer.records().len(), 2);

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("escape.txt");
    let guarded = RecordingObserver::new();
    let denied = WriteFileTool
        .run(
            &boundary_ctx(dir.path(), Some(guarded.clone())),
            WriteFileArgs {
                file_path: target.to_string_lossy().into_owned(),
                content: "nope".into(),
            },
        )
        .await;
    assert!(!denied.ok);
    assert!(denied.prompt_text.starts_with("permission denied"));
    assert!(!target.exists());
    assert_eq!(guarded.calls.load(Ordering::SeqCst), 0);

    let reverted = dir.path().join("partial-nope.txt");
    fs::write(&reverted, b"old").unwrap();
    let fault_path = reverted.clone();
    inject_write_fault(reverted.clone(), move |result| {
        fs::write(&fault_path, b"old").expect("restore");
        let _ = result;
        Err(std::io::Error::other("write failed before bytes stayed"))
    });
    let failed = WriteFileTool
        .run(
            &ctx,
            WriteFileArgs {
                file_path: "partial-nope.txt".into(),
                content: "new".into(),
            },
        )
        .await;
    assert!(
        !failed.ok,
        "a write that keeps the previous bytes is not success"
    );
    assert_eq!(fs::read(&reverted).unwrap(), b"old");
    assert_eq!(observer.records().len(), 2);
}

#[tokio::test]
async fn changes_observer_records_verified_partial_write() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("partial.txt");
    fs::write(&path, b"old").unwrap();
    let observer = RecordingObserver::new();
    inject_write_fault(&path, |result| {
        result.and_then(|()| Err(std::io::Error::other("bytes landed, later step failed")))
    });
    let result = WriteFileTool
        .run(
            &ctx_with(dir.path(), observer.clone()),
            WriteFileArgs {
                file_path: "partial.txt".into(),
                content: "new".into(),
            },
        )
        .await;
    assert!(!result.ok, "{}", result.prompt_text);
    assert_eq!(fs::read(&path).unwrap(), b"new");
    let records = observer.records();
    assert_eq!(
        records.len(),
        1,
        "landed bytes are recorded even when write_ok is false"
    );
    assert!(!records[0].write_ok);
    assert_eq!(records[0].bytes, b"new");
}

#[tokio::test]
async fn changes_observer_failure_preserves_tool_result() {
    let dir = tempfile::tempdir().unwrap();
    let plain = WriteFileTool
        .run(
            &ctx_at(&dir),
            WriteFileArgs {
                file_path: "plain.txt".into(),
                content: "hello\n".into(),
            },
        )
        .await;
    assert!(plain.ok, "{}", plain.prompt_text);
    assert_eq!(plain.prompt_text, "wrote 1 lines to plain.txt");
    assert_eq!(fs::read(dir.path().join("plain.txt")).unwrap(), b"hello\n");

    let denied_read = WriteFileTool
        .run(
            &read_policy_ctx(dir.path(), RuleAction::Deny),
            WriteFileArgs {
                file_path: "readable-guard.txt".into(),
                content: "still written\n".into(),
            },
        )
        .await;
    assert!(
        denied_read.ok,
        "no observer must not add a read that the write guard already allowed: {}",
        denied_read.prompt_text
    );
    assert_eq!(
        fs::read(dir.path().join("readable-guard.txt")).unwrap(),
        b"still written\n"
    );

    let silent = Arc::new(SilentFailure {
        calls: AtomicUsize::new(0),
    });
    let failed_observer = WriteFileTool
        .run(
            &ctx_with(dir.path(), silent.clone()),
            WriteFileArgs {
                file_path: "plain.txt".into(),
                content: "hello again\n".into(),
            },
        )
        .await;
    assert!(silent.calls.load(Ordering::SeqCst) >= 1);
    assert!(failed_observer.ok, "{}", failed_observer.prompt_text);
    assert_eq!(failed_observer.prompt_text, "wrote 1 lines to plain.txt");
    assert_eq!(
        fs::read(dir.path().join("plain.txt")).unwrap(),
        b"hello again\n"
    );

    let panic_after = Arc::new(PanicAfter {
        saw_before: AtomicBool::new(false),
    });
    let panicked = WriteFileTool
        .run(
            &ctx_with(dir.path(), panic_after.clone()),
            WriteFileArgs {
                file_path: "panic.txt".into(),
                content: "kept\n".into(),
            },
        )
        .await;
    assert!(panic_after.saw_before.load(Ordering::SeqCst));
    assert!(panicked.ok, "{}", panicked.prompt_text);
    assert_eq!(panicked.prompt_text, "wrote 1 lines to panic.txt");
    assert_eq!(fs::read(dir.path().join("panic.txt")).unwrap(), b"kept\n");

    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("nope.txt");
    let guard = RecordingObserver::new();
    let denied = WriteFileTool
        .run(
            &boundary_ctx(dir.path(), Some(guard.clone())),
            WriteFileArgs {
                file_path: target.to_string_lossy().into_owned(),
                content: "secret".into(),
            },
        )
        .await;
    assert!(!denied.ok);
    assert!(denied.prompt_text.starts_with("permission denied"));
    assert!(!target.exists());
    assert_eq!(guard.calls.load(Ordering::SeqCst), 0);
    assert!(guard.records().is_empty());
}

#[test]
fn mutation_intent_covers_create_and_modify() {
    let cwd = std::path::Path::new("/tmp");
    assert!(matches!(
        mutation_intent_for(cwd, "write_file", &serde_json::json!({"file_path": "a.txt"})),
        Some(MutationIntent::Write { raw_path }) if raw_path == "a.txt"
    ));
    assert!(matches!(
        mutation_intent_for(
            cwd,
            "edit_file",
            &serde_json::json!({"file_path": "b.txt"})
        ),
        Some(MutationIntent::Write { raw_path }) if raw_path == "b.txt"
    ));
    assert!(
        mutation_intent_for(cwd, "delete_file", &serde_json::json!({"path": "c.txt"})).is_none()
    );
    assert!(
        mutation_intent_for(cwd, "read_file", &serde_json::json!({"file_path": "a.txt"})).is_none()
    );
    assert!(mutation_intent_for(cwd, "grep", &serde_json::json!({"pattern": "x"})).is_none());
    assert!(mutation_intent_for(cwd, "list_dir", &serde_json::json!({"file_path": "."})).is_none());
}

fn tracked(ctx: ToolContext) -> ToolContext {
    ctx.with_file_reads(
        tools::FileReadPathMode::default(),
        tools::FileReadState::default(),
    )
}

async fn overwrite(ctx: &ToolContext, path: &str, content: &str) -> ToolRunResult {
    WriteFileTool
        .run(
            ctx,
            WriteFileArgs {
                file_path: path.into(),
                content: content.into(),
            },
        )
        .await
}

async fn replace_note(ctx: &ToolContext, old: &str, new: &str) -> ToolRunResult {
    EditFileTool
        .run(
            ctx,
            EditFileArgs {
                file_path: "note".into(),
                old_string: old.into(),
                new_string: new.into(),
                replace_all: false,
            },
        )
        .await
}

#[tokio::test]
async fn read_before_edit_rejects_same_size_rewrite_even_when_mtime_matches() {
    for whole_file in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note");
        fs::write(&target, "old").unwrap();
        let ctx = tracked(ctx_at(&dir));
        let file = fs::OpenOptions::new().write(true).open(&target).unwrap();
        let mtime = file.metadata().unwrap().modified().unwrap();
        assert!(read_note(&ctx, None, None).await.ok);
        fs::write(&target, "new").unwrap();
        file.set_modified(mtime).unwrap();
        let result = if whole_file {
            overwrite(&ctx, "note", "mine").await
        } else {
            replace_note(&ctx, "new", "mine").await
        };
        assert!(
            !result.ok && result.prompt_text.contains("changed since"),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        fs::write(&target, "old").unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        let result = if whole_file {
            overwrite(&ctx, "note", "mine").await
        } else {
            replace_note(&ctx, "old", "mine").await
        };
        assert!(result.ok, "{result:?}");
    }
}

struct ConcurrentCreator {
    symlink: bool,
}

#[async_trait]
impl FileChangeObserver for ConcurrentCreator {
    async fn before_write(&self, _ctx: &ToolContext, path: &Path) -> Option<FileChangeToken> {
        assert!(!path.exists());
        if self.symlink {
            std::os::unix::fs::symlink("other", path).unwrap();
        } else {
            fs::write(path, "concurrent").unwrap();
        }
        None
    }

    async fn after_write(&self, _ctx: &ToolContext, _token: FileChangeToken, _ok: bool) {}
}

#[tokio::test]
async fn conditional_create_preserves_concurrently_created_file() {
    for symlink in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("other");
        fs::write(&other, "concurrent").unwrap();
        let ctx = tracked(ctx_at(&dir)).with_changes(Arc::new(ConcurrentCreator { symlink }));
        let result = overwrite(&ctx, "note", "mine").await;
        assert!(!result.ok, "{result:?}");
        let target = dir.path().join("note");
        assert_eq!(fs::read_to_string(&target).unwrap(), "concurrent");
        assert_eq!(fs::symlink_metadata(&target).unwrap().is_symlink(), symlink);
        assert_eq!(fs::read_to_string(&other).unwrap(), "concurrent");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
    let dir = tempfile::tempdir().unwrap();
    let result = overwrite(&tracked(ctx_at(&dir)), "sub/dir/note", "mine").await;
    assert!(result.ok, "{result:?}");
    assert_eq!(
        fs::read_to_string(dir.path().join("sub/dir/note")).unwrap(),
        "mine"
    );
}

fn accept(ctx: &ToolContext, result: ToolRunResult) -> ToolRunResult {
    if result.ok {
        if let Some(evidence) = &result.file_read_evidence {
            ctx.file_reads.as_ref().unwrap().apply(evidence);
        }
    }
    result
}

async fn read_note(ctx: &ToolContext, offset: Option<i64>, limit: Option<usize>) -> ToolRunResult {
    use tools::implementations::read_file::{ReadFileArgs, ReadFileTool};
    accept(
        ctx,
        ReadFileTool
            .run(
                ctx,
                ReadFileArgs {
                    file_path: "note".into(),
                    offset,
                    limit,
                },
            )
            .await,
    )
}

#[cfg(unix)]
#[tokio::test]
async fn edit_and_write_preserve_executable_and_refuse_read_only_or_linked_files() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let ctx = ctx_at(&dir);
    let path = dir.path().join("note");
    fs::write(&path, "old").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(replace_note(&ctx, "old", "next").await.ok);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(overwrite(&ctx, "note", "new").await.ok);
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o755
    );
    let link = dir.path().join("alias");
    symlink(&path, &link).unwrap();
    assert!(!overwrite(&ctx, "alias", "unexpected").await.ok);
    assert!(link.is_symlink());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(!replace_note(&ctx, "new", "changed").await.ok);
    assert!(!overwrite(&ctx, "note", "changed").await.ok);
    assert_eq!(fs::read_to_string(&path).unwrap(), "new");
}

#[tokio::test]
async fn first_edit_records_version_without_authorizing_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    fs::write(&path, "old").unwrap();
    let ctx = tracked(ctx_at(&dir));
    assert!(!overwrite(&ctx, "note", "wrong").await.ok);
    assert!(accept(&ctx, replace_note(&ctx, "old", "next").await).ok);
    assert!(!overwrite(&ctx, "note", "wrong").await.ok);
    fs::write(&path, "next plus external").unwrap();
    let stale = replace_note(&ctx, "next", "last").await;
    assert!(
        !stale.ok && stale.prompt_text.contains("read_file"),
        "{stale:?}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "next plus external");
    fs::write(&path, "old").unwrap();
    assert!(read_note(&ctx, None, None).await.ok);
    assert!(accept(&ctx, replace_note(&ctx, "old", "next").await).ok);
    assert!(accept(&ctx, overwrite(&ctx, "note", "changed").await).ok);
    assert!(replace_note(&ctx, "changed", "again").await.ok);
}

#[tokio::test]
async fn overwrite_requires_a_nonempty_selection_or_a_real_empty_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    fs::write(&path, "old").unwrap();
    for (offset, limit) in [(Some(2), None), (Some(1), Some(0))] {
        let ctx = tracked(ctx_at(&dir));
        let read = read_note(&ctx, offset, limit).await;
        assert!(read.ok && read.prompt_text.is_empty(), "{read:?}");
        let denied = overwrite(&ctx, "note", "wrong").await;
        assert!(!denied.ok, "{denied:?}");
        assert_eq!(
            denied.prompt_text,
            "Read \"note\" with read_file before overwriting it. grep and shell output do not count."
        );
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    let ctx = tracked(ctx_at(&dir));
    fs::write(&path, "").unwrap();
    assert!(read_note(&ctx, None, None).await.ok);
    assert!(accept(&ctx, overwrite(&ctx, "note", "new").await).ok);
    assert!(overwrite(&ctx, "note", "again").await.ok);
    assert_eq!(fs::read(&path).unwrap(), b"again");
}

#[tokio::test]
async fn partial_read_allows_overwrite_after_a_confirmed_edit() {
    for delete in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("note"), "a\nb\nc\nd\ne\n").unwrap();
        let ctx = tracked(ctx_at(&dir));
        assert!(read_note(&ctx, Some(1), Some(2)).await.ok);
        let edit = if delete {
            replace_note(&ctx, "a\nb\n", "").await
        } else {
            replace_note(&ctx, "a", "A").await
        };
        assert!(accept(&ctx, edit).ok);
        let result = overwrite(&ctx, "note", "new").await;
        assert!(result.ok, "delete={delete}: {result:?}");
        assert_eq!(fs::read(dir.path().join("note")).unwrap(), b"new");
    }
}

#[tokio::test]
async fn partial_read_checks_the_normalized_hash_of_the_entire_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    for (current, unchanged) in [
        ("first\nvisible\nlast\n", true),
        ("\u{feff}first\r\nvisible\r\nlast\r\n", true),
        ("first\nvisible\nlost\n", false),
        ("first\nvisible\nlast", false),
    ] {
        fs::write(&path, "first\nvisible\nlast\n").unwrap();
        let ctx = tracked(ctx_at(&dir));
        let read = read_note(&ctx, Some(2), Some(1)).await;
        assert!(read.ok, "{read:?}");
        assert_eq!(
            read.prompt_text,
            "2|visible\n[1 more line in file. Use offset=3 to continue.]"
        );
        fs::write(&path, current).unwrap();
        let result = overwrite(&ctx, "note", "replacement").await;
        assert_eq!(result.ok, unchanged, "{current:?}: {result:?}");
        if unchanged {
            assert_eq!(fs::read(&path).unwrap(), b"replacement");
        } else {
            assert!(result.prompt_text.contains("changed since"), "{result:?}");
            assert_eq!(fs::read(&path).unwrap(), current.as_bytes());
        }
    }
}

#[tokio::test]
async fn truncated_line_still_checks_changes_in_the_hidden_text() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note");
    let ctx = tracked(ctx_at(&dir));
    let padding = "x".repeat(tools::MAX_DISPLAY_BYTES);
    fs::write(&path, format!("{padding}before{padding}")).unwrap();
    let read = read_note(&ctx, Some(1), Some(1)).await;
    assert!(read.ok && read.prompt_text.starts_with("1|x"));
    assert!(read
        .prompt_text
        .contains("exceeds 16KB (16384 bytes) limit"));
    assert!(read.prompt_text.contains("truncation"));
    assert!(read.prompt_text.contains("bash"));
    assert!(!read.prompt_text.contains("before"));

    let changed = format!("{padding}AFTER!{padding}");
    fs::write(&path, &changed).unwrap();
    let result = overwrite(&ctx, "note", "wrong").await;
    assert!(
        !result.ok && result.prompt_text.contains("changed since"),
        "{result:?}"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), changed);
}

#[tokio::test]
async fn read_before_edit_read_ask_requires_proved_absence() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = tracked(read_policy_ctx(dir.path(), RuleAction::Ask));
    let first = accept(&ctx, overwrite(&ctx, "note", "created").await);
    assert!(first.ok, "{first:?}");
    let second = overwrite(&ctx, "note", "replacement").await;
    assert!(!second.ok);
    assert_eq!(
        fs::read_to_string(dir.path().join("note")).unwrap(),
        "created"
    );
}

#[derive(Default)]
struct SnapshotFixture {
    text: Mutex<String>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    fail_read: AtomicBool,
    deny_write: AtomicBool,
    change_before_commit: AtomicBool,
    diverge_after_commit: AtomicBool,
}

#[async_trait]
impl tools::FileBackend for SnapshotFixture {
    async fn resolve(
        &self,
        path: &Path,
        _intent: tools::FileIntent,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::PathIdentity> {
        Ok(tools::PathIdentity {
            authority: self.authority(),
            namespace: "native".into(),
            logical_path: path.into(),
            verified: path.to_string_lossy().into_owned(),
        })
    }

    async fn read_text(
        &self,
        _path: &tools::PathIdentity,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::TextSnapshot> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        if self.fail_read.swap(false, Ordering::SeqCst) {
            return Err(tools::BackendError::io("transient"));
        }
        let text = self.text.lock().unwrap().clone();
        Ok(tools::TextSnapshot::Present {
            revision: tools::TextRevision {
                token: text.clone(),
            },
            text,
        })
    }

    async fn read_binary(
        &self,
        _path: &tools::PathIdentity,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<Vec<u8>> {
        Ok(self.text.lock().unwrap().as_bytes().to_vec())
    }

    async fn list_dir(
        &self,
        _path: &tools::PathIdentity,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<Vec<tools::DirectoryEntry>> {
        panic!("unexpected directory listing")
    }

    fn supports_conditional_create(&self) -> bool {
        true
    }

    async fn is_absent_for_write(
        &self,
        _path: &tools::PathIdentity,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<bool> {
        panic!("unexpected existence probe");
    }

    async fn write_text(
        &self,
        _path: &tools::PathIdentity,
        submitted: &str,
        precondition: tools::WritePrecondition,
        _op: &tools::BackendOperationContext,
    ) -> tools::BackendResult<tools::WriteReceipt> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        if self.deny_write.load(Ordering::SeqCst) {
            return Err(tools::BackendError::denied("private text").with_untrusted_detail());
        }
        let mut text = self.text.lock().unwrap();
        if self.change_before_commit.swap(false, Ordering::SeqCst) {
            assert_eq!(
                precondition,
                tools::WritePrecondition::CheckRevision(tools::TextRevision {
                    token: "old".into()
                })
            );
            *text = "concurrent".into();
        }
        if let tools::WritePrecondition::CheckRevision(revision) = precondition {
            if revision.token != *text {
                return Err(tools::BackendError::conflict("concurrent write"));
            }
        }
        *text = submitted.into();
        if self.diverge_after_commit.load(Ordering::SeqCst) {
            *text = "client buffer".into();
        }
        Ok(tools::WriteReceipt {
            after_invalid: false,
            operation_id: "id".into(),
            guarantee: tools::WriteGuarantee::BestEffort,
            after: Some(tools::TextSnapshot::Present {
                text: text.clone(),
                revision: tools::TextRevision {
                    token: text.clone(),
                },
            }),
        })
    }
}

async fn edit_fixture(ctx: &ToolContext, whole: bool) -> ToolRunResult {
    if whole {
        overwrite(ctx, "note", "mine").await
    } else {
        replace_note(ctx, "old", "mine").await
    }
}

#[tokio::test]
async fn read_before_edit_commits_only_the_verified_revision() {
    for whole in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(SnapshotFixture::default());
        *backend.text.lock().unwrap() = "old".into();
        let ctx = tracked(ctx_at(&dir).with_files(backend.clone()));
        assert!(read_note(&ctx, None, None).await.ok);
        backend.change_before_commit.store(true, Ordering::SeqCst);
        let result = edit_fixture(&ctx, whole).await;
        assert!(
            !result.ok && result.prompt_text.contains("concurrent write"),
            "{result:?}"
        );
        assert!(result.file_read_evidence.is_none());
        assert_eq!(*backend.text.lock().unwrap(), "concurrent");
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn read_before_edit_snapshot_error_never_retries_into_write() {
    for whole in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(SnapshotFixture::default());
        *backend.text.lock().unwrap() = "old".into();
        let ctx = tracked(ctx_at(&dir).with_files(backend.clone()));
        assert!(read_note(&ctx, None, None).await.ok);
        backend.fail_read.store(true, Ordering::SeqCst);
        let result = edit_fixture(&ctx, whole).await;
        assert!(!result.ok && result.prompt_text.contains("transient"));
        assert_eq!(backend.reads.load(Ordering::SeqCst), 1);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 0);
        backend.diverge_after_commit.store(true, Ordering::SeqCst);
        let next = edit_fixture(&ctx, whole).await;
        assert!(next.ok && next.file_read_evidence.is_none(), "{next:?}");
        assert_eq!(backend.reads.load(Ordering::SeqCst), 2);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn read_before_edit_read_denied_preserves_prior_existence_unknown() {
    for existing in ["", "previous"] {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(SnapshotFixture::default());
        *backend.text.lock().unwrap() = existing.into();
        let ctx =
            tracked(read_policy_ctx(dir.path(), RuleAction::Deny).with_files(backend.clone()));
        let result = overwrite(&ctx, "note", "mine").await;
        assert!(result.ok);
        assert!(
            matches!(result.display, Some(ToolDisplayData::Edit(edit)) if edit.prior_existence_unknown)
        );
        assert_eq!(backend.reads.load(Ordering::SeqCst), 0);
        assert_eq!(backend.writes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn read_before_edit_editor_buffer_must_match_disk() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("note"), "disk").unwrap();
    let ctx = tracked(ctx_at(&dir));
    let editor = Arc::new(SnapshotFixture::default());
    *editor.text.lock().unwrap() = "unsaved".into();
    assert!(
        read_note(&ctx.clone().with_files(editor), None, None)
            .await
            .ok
    );
    let edit = overwrite(&ctx, "note", "replacement").await;
    assert!(
        !edit.ok && edit.prompt_text.contains("changed since"),
        "{edit:?}"
    );
    assert_eq!(fs::read_to_string(dir.path().join("note")).unwrap(), "disk");
}

#[tokio::test]
async fn commit_denied_preserves_safe_outcome_for_both_edits() {
    for whole in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(SnapshotFixture::default());
        *backend.text.lock().unwrap() = "old".into();
        let ctx = tracked(ctx_at(&dir).with_files(backend.clone()));
        assert!(read_note(&ctx, None, None).await.ok);
        backend.deny_write.store(true, Ordering::SeqCst);
        let result = edit_fixture(&ctx, whole).await;
        assert_eq!(result.outcome, protocol::InvocationOutcome::Denied);
        assert!(
            result.prompt_text.contains("operation denied")
                && !result.prompt_text.contains("private text")
        );
        assert!(result.file_read_evidence.is_none());
    }
}

#[tokio::test]
async fn home_path_preview_execution_and_write_boundary_match_target_identity() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("ws");
    let home = tmp.path().join("home");
    fs::create_dir_all(&cwd).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(cwd.join("same.txt"), "workspace-version\n").unwrap();
    fs::write(home.join("same.txt"), "home-version\n").unwrap();

    // 1. $HOME explicitly writable: preview and execution both target $HOME/same.txt.
    let writable_policy = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![home.clone()],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let allow_home_ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_home_dir(Some(home.clone()))
        .with_guards(
            Some(ReadPathGuard::from_policy(&writable_policy, cwd.clone())),
            Some(WritePathGuard::from_policy(&writable_policy, cwd.clone())),
        );
    for (idx, raw) in ["$HOME/same.txt", "~/same.txt"].into_iter().enumerate() {
        let preview = tools::permission_preview(
            &allow_home_ctx,
            &format!("prev-{idx}"),
            "edit_file",
            &serde_json::json!({
                "file_path": raw,
                "old_string": "home-version",
                "new_string": "home-updated"
            }),
        )
        .await;
        let Some(ToolDisplayData::Edit(diff)) = preview.display else {
            panic!("expected preview diff for {raw}: {preview:?}");
        };
        assert_eq!(diff.path, "$HOME/same.txt");
        assert!(diff
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .any(|l| l.text == "home-updated"));
    }

    let edit_res = EditFileTool
        .run(
            &allow_home_ctx,
            EditFileArgs {
                file_path: "$HOME/same.txt".into(),
                old_string: "home-version".into(),
                new_string: "home-updated".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(edit_res.ok, "{}", edit_res.prompt_text);
    assert_eq!(
        fs::read_to_string(home.join("same.txt")).unwrap(),
        "home-updated\n"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("same.txt")).unwrap(),
        "workspace-version\n"
    );

    // 2. $HOME NOT in writable_roots: rejected without ever modifying workspace/same.txt.
    let readonly_home_policy = SessionPolicy {
        policy: PermissionPolicy::default(),
        writable_roots: vec![],
        enforce_workspace_boundary: true,
        bash_enforcement: tools::BashEnforcement::Unrestricted,
        sandbox_available: false,
    };
    let deny_home_ctx = ToolContext::new(cwd.clone(), CancellationToken::new())
        .with_home_dir(Some(home.clone()))
        .with_guards(
            Some(ReadPathGuard::from_policy(
                &readonly_home_policy,
                cwd.clone(),
            )),
            Some(WritePathGuard::from_policy(
                &readonly_home_policy,
                cwd.clone(),
            )),
        );
    let blocked = EditFileTool
        .run(
            &deny_home_ctx,
            EditFileArgs {
                file_path: "$HOME/same.txt".into(),
                old_string: "home-updated".into(),
                new_string: "hacked".into(),
                replace_all: false,
            },
        )
        .await;
    assert!(!blocked.ok);
    assert_eq!(
        fs::read_to_string(home.join("same.txt")).unwrap(),
        "home-updated\n"
    );
    assert_eq!(
        fs::read_to_string(cwd.join("same.txt")).unwrap(),
        "workspace-version\n"
    );
}
