use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tools::implementations::grep::{GrepArgs, GrepTool};
use tools::{
    BackendError, BackendOperationContext, BackendResult, DirectoryEntry, DirectoryEntryKind,
    FileBackend, FileIntent, PathIdentity, TextRevision, TextSnapshot, Tool, ToolContext,
    ToolDisplayData, WritePrecondition, WriteReceipt,
};

struct FixtureBackend {
    files: BTreeMap<PathBuf, String>,
    dirs: BTreeMap<PathBuf, Vec<DirectoryEntry>>,
    reads: Mutex<Vec<PathBuf>>,
    lists: Mutex<Vec<PathBuf>>,
    cycle: Option<PathBuf>,
    bulk_entries: usize,
    list_count: AtomicUsize,
}

impl FixtureBackend {
    fn from_directory(root: &Path) -> Self {
        fn visit(
            dir: &Path,
            files: &mut BTreeMap<PathBuf, String>,
            dirs: &mut BTreeMap<PathBuf, Vec<DirectoryEntry>>,
        ) {
            let mut entries = Vec::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let metadata = entry.file_type().unwrap();
                let kind = if metadata.is_dir() {
                    visit(&path, files, dirs);
                    DirectoryEntryKind::Directory
                } else if metadata.is_file() {
                    files.insert(path.clone(), std::fs::read_to_string(&path).unwrap());
                    DirectoryEntryKind::File
                } else {
                    DirectoryEntryKind::Symlink
                };
                entries.push(DirectoryEntry { path, kind });
            }
            entries.sort_by(|a, b| a.path.cmp(&b.path));
            dirs.insert(dir.to_path_buf(), entries);
        }
        let mut files = BTreeMap::new();
        let mut dirs = BTreeMap::new();
        visit(root, &mut files, &mut dirs);
        Self {
            files,
            dirs,
            reads: Mutex::new(Vec::new()),
            lists: Mutex::new(Vec::new()),
            cycle: None,
            bulk_entries: 0,
            list_count: AtomicUsize::new(0),
        }
    }

    fn cyclic(root: &Path) -> Self {
        Self {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            reads: Mutex::new(Vec::new()),
            lists: Mutex::new(Vec::new()),
            cycle: Some(root.to_path_buf()),
            bulk_entries: 0,
            list_count: AtomicUsize::new(0),
        }
    }

    fn bulk() -> Self {
        Self {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            reads: Mutex::new(Vec::new()),
            lists: Mutex::new(Vec::new()),
            cycle: None,
            bulk_entries: 100_000,
            list_count: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl FileBackend for FixtureBackend {
    fn authority(&self) -> String {
        "remote-grep-test".into()
    }

    async fn resolve(
        &self,
        path: &Path,
        _intent: FileIntent,
        _op: &BackendOperationContext,
    ) -> BackendResult<PathIdentity> {
        Ok(PathIdentity {
            authority: self.authority(),
            namespace: "remote-grep-test".into(),
            logical_path: path.to_path_buf(),
            verified: "fixture".into(),
        })
    }

    async fn read_text(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<TextSnapshot> {
        self.reads.lock().unwrap().push(path.logical_path.clone());
        Ok(match self.files.get(&path.logical_path) {
            Some(text) => TextSnapshot::Present {
                text: text.clone(),
                revision: TextRevision { token: "r1".into() },
            },
            None => TextSnapshot::Missing,
        })
    }

    async fn read_binary(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<u8>> {
        self.files
            .get(&path.logical_path)
            .map(|text| text.as_bytes().to_vec())
            .ok_or_else(|| BackendError::not_found("missing"))
    }

    async fn list_dir(
        &self,
        path: &PathIdentity,
        _op: &BackendOperationContext,
    ) -> BackendResult<Vec<DirectoryEntry>> {
        self.lists.lock().unwrap().push(path.logical_path.clone());
        let count = self.list_count.fetch_add(1, Ordering::SeqCst) + 1;
        if self.bulk_entries > 0 {
            return Ok((0..self.bulk_entries)
                .map(|index| DirectoryEntry {
                    path: path.logical_path.join(format!("entry-{index}.txt")),
                    kind: DirectoryEntryKind::File,
                })
                .collect());
        }
        if let Some(root) = &self.cycle {
            if count > 12 {
                return Err(BackendError::io("fixture stopped repeated traversal"));
            }
            return Ok(vec![DirectoryEntry {
                path: root.clone(),
                kind: DirectoryEntryKind::Directory,
            }]);
        }
        self.dirs
            .get(&path.logical_path)
            .cloned()
            .ok_or_else(|| BackendError::not_found("not a directory"))
    }

    async fn write_text(
        &self,
        _path: &PathIdentity,
        _text: &str,
        _precondition: WritePrecondition,
        _op: &BackendOperationContext,
    ) -> BackendResult<WriteReceipt> {
        Err(BackendError::unsupported("read-only fixture"))
    }
}

fn write(root: &Path, path: &str, content: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn args(value: serde_json::Value) -> GrepArgs {
    serde_json::from_value(value).unwrap()
}

fn contexts(root: &Path) -> (ToolContext, ToolContext, Arc<FixtureBackend>) {
    let backend = Arc::new(FixtureBackend::from_directory(root));
    let native = ToolContext::new(root.to_path_buf(), CancellationToken::new());
    let remote =
        ToolContext::new(root.to_path_buf(), CancellationToken::new()).with_files(backend.clone());
    (native, remote, backend)
}

#[tokio::test]
async fn remote_content_search_matches_native_context_and_multiline() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "ctx.rs", "aaa\nneedle\nbbb\nfoo\nbar\n");
    let (native, remote, _) = contexts(root.path());
    for input in [
        serde_json::json!({"pattern":"needle", "path":"ctx.rs", "context":1}),
        serde_json::json!({"pattern":"needle", "path":"ctx.rs", "context":2}),
        serde_json::json!({"pattern":"foo.bar", "path":"ctx.rs", "multiline":true}),
    ] {
        let expected = GrepTool.run(&native, args(input.clone())).await;
        let actual = GrepTool.run(&remote, args(input.clone())).await;
        assert!(
            expected.ok && expected.prompt_text.contains("Found "),
            "native rg fixture failed: {expected:?}"
        );
        assert!(actual.ok, "input={input}, remote={actual:?}");
        assert_eq!(actual.prompt_text, expected.prompt_text, "input={input}");
        assert_eq!(actual.summary, expected.summary, "input={input}");
        assert!(
            matches!(actual.display.as_ref(), Some(ToolDisplayData::Search(_))),
            "remote should provide structured search output"
        );
        assert_eq!(
            actual.display, expected.display,
            "structured display input={input}"
        );
    }
}

#[tokio::test]
async fn remote_glob_and_type_filter_match_native_selection() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "a.rs", "needle\n");
    write(root.path(), "b.py", "needle\n");
    write(root.path(), "c.txt", "needle\n");
    let (native, remote, _) = contexts(root.path());
    for (input, included, excluded) in [
        (
            serde_json::json!({"pattern":"needle", "type":"rust"}),
            vec!["a.rs"],
            vec!["b.py", "c.txt"],
        ),
        (
            serde_json::json!({"pattern":"needle", "glob":"*.{rs,py}"}),
            vec!["a.rs", "b.py"],
            vec!["c.txt"],
        ),
        (
            serde_json::json!({"pattern":"needle", "glob":"*.r?"}),
            vec!["a.rs"],
            vec!["b.py", "c.txt"],
        ),
    ] {
        let expected = GrepTool.run(&native, args(input.clone())).await;
        let actual = GrepTool.run(&remote, args(input.clone())).await;
        assert!(
            expected.ok && actual.ok,
            "input={input}, native={expected:?}, remote={actual:?}"
        );
        for path in included {
            assert!(
                expected.prompt_text.contains(path) && actual.prompt_text.contains(path),
                "input={input}, missing {path}: {actual:?}"
            );
        }
        for path in excluded {
            assert!(
                !expected.prompt_text.contains(path) && !actual.prompt_text.contains(path),
                "input={input}, unexpected {path}: {actual:?}"
            );
        }
        assert_eq!(actual.summary, expected.summary, "input={input}");
    }
    let input = serde_json::json!({"pattern":"needle", "type":"not-a-real-type"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        !expected.ok && !actual.ok,
        "unknown type must fail; native={expected:?}, remote={actual:?}"
    );
}

#[tokio::test]
async fn remote_search_respects_gitignore_and_hidden_entries() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".gitignore", "excluded.txt\n");
    write(root.path(), "visible.txt", "needle\n");
    write(root.path(), "excluded.txt", "needle\n");
    write(root.path(), ".hidden.txt", "needle\n");
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    for excluded in ["excluded.txt", ".hidden.txt"] {
        assert!(
            !expected.prompt_text.contains(excluded) && !actual.prompt_text.contains(excluded),
            "ignored/hidden file appeared: {excluded}: {actual:?}"
        );
    }
    assert!(
        expected.prompt_text.contains("visible.txt") && actual.prompt_text.contains("visible.txt")
    );
    assert!(
        !backend
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|path| path.ends_with("excluded.txt") || path.ends_with(".hidden.txt")),
        "ignored entries must not be read"
    );
}

#[tokio::test]
async fn remote_directory_cycle_fails_before_repeated_listing() {
    let root = tempfile::tempdir().unwrap();
    let backend = Arc::new(FixtureBackend::cyclic(root.path()));
    let ctx = ToolContext::new(root.path().to_path_buf(), CancellationToken::new())
        .with_files(backend.clone());
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        GrepTool.run(&ctx, args(serde_json::json!({"pattern":"needle"}))),
    )
    .await
    .expect("cyclic search must stop");
    let count = backend.list_count.load(Ordering::SeqCst);
    assert!(
        !result.ok && count <= 1,
        "cycle must not be retraversed: list_count={count}, result={result:?}"
    );
}

#[tokio::test]
async fn remote_directory_budget_fails_before_reading_an_unbounded_batch() {
    let root = tempfile::tempdir().unwrap();
    let backend = Arc::new(FixtureBackend::bulk());
    let ctx = ToolContext::new(root.path().to_path_buf(), CancellationToken::new())
        .with_files(backend.clone());
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        GrepTool.run(&ctx, args(serde_json::json!({"pattern":"needle"}))),
    )
    .await
    .expect("oversized listing must stop");
    assert!(
        !result.ok && result.prompt_text.contains("limit"),
        "oversized listing must report a resource limit: {result:?}"
    );
    let reads = backend.reads.lock().unwrap();
    assert!(
        reads.len() <= 1,
        "no listed files should be read after entry limit: {}",
        reads.len()
    );
}

#[tokio::test]
async fn remote_search_respects_repository_exclude() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), ".git/info/exclude", "ignored.txt\n");
    write(root.path(), "visible.txt", "needle\n");
    write(root.path(), "ignored.txt", "needle\n");
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        expected.prompt_text.contains("visible.txt") && actual.prompt_text.contains("visible.txt")
    );
    assert!(
        !expected.prompt_text.contains("ignored.txt")
            && !actual.prompt_text.contains("ignored.txt")
    );
    assert!(!backend
        .reads
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("ignored.txt")));
}

#[tokio::test]
async fn remote_search_respects_parent_gitignore_for_subdirectory() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".gitignore", "ignored.txt\n");
    write(root.path(), "src/visible.txt", "needle\n");
    write(root.path(), "src/ignored.txt", "needle\n");
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle", "path":"src"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        expected.prompt_text.contains("visible.txt") && actual.prompt_text.contains("visible.txt")
    );
    assert!(
        !expected.prompt_text.contains("ignored.txt")
            && !actual.prompt_text.contains("ignored.txt")
    );
    assert!(!backend
        .reads
        .lock()
        .unwrap()
        .iter()
        .any(|path| path.ends_with("ignored.txt")));
}

#[tokio::test]
async fn remote_search_does_not_require_remote_cwd_on_agent_host() {
    let root = PathBuf::from(format!(
        "/tandrio-virtual-workspace-{}",
        uuid::Uuid::now_v7()
    ));
    assert!(!root.exists());
    let file = root.join("note.txt");
    let backend = Arc::new(FixtureBackend {
        files: BTreeMap::from([(file, "needle\n".into())]),
        dirs: BTreeMap::new(),
        reads: Mutex::new(Vec::new()),
        lists: Mutex::new(Vec::new()),
        cycle: None,
        bulk_entries: 0,
        list_count: AtomicUsize::new(0),
    });
    let ctx = ToolContext::new(root.clone(), CancellationToken::new()).with_files(backend);
    let result = GrepTool
        .run(
            &ctx,
            args(serde_json::json!({"pattern":"needle", "path":"note.txt"})),
        )
        .await;
    assert!(
        result.ok && result.prompt_text.contains("needle"),
        "remote cwd {root:?} must not be used as local process cwd: {result:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn remote_search_cancellation_reaps_rg_child() {
    if let Ok(root) = std::env::var("ACP_REMOTE_GREP_CANCEL_CHILD") {
        let root = PathBuf::from(root);
        let pid_file = PathBuf::from(std::env::var("ACP_REMOTE_GREP_PID_FILE").unwrap());
        let backend = Arc::new(FixtureBackend::from_directory(&root));
        let cancellation = CancellationToken::new();
        let ctx = ToolContext::new(root, cancellation.clone()).with_files(backend);
        let search = tokio::spawn(async move {
            GrepTool
                .run(
                    &ctx,
                    args(serde_json::json!({"pattern":"needle", "path":"note.txt"})),
                )
                .await
        });
        let ready = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(pid) = std::fs::read_to_string(&pid_file) {
                    if let Ok(pid) = pid.trim().parse::<libc::pid_t>() {
                        break pid;
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if ready.is_err() {
            cancellation.cancel();
            let outcome = tokio::time::timeout(std::time::Duration::from_secs(3), search).await;
            panic!("controlled rg child never entered file search: {outcome:?}");
        }
        let pid = ready.unwrap();
        let alive = unsafe { libc::kill(pid, 0) };
        assert_eq!(
            alive,
            0,
            "controlled rg child exited before cancellation: {}",
            std::io::Error::last_os_error()
        );
        cancellation.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), search)
            .await
            .expect("cancelled search must return")
            .unwrap();
        assert!(
            !result.ok && result.summary.contains("cancelled"),
            "{result:?}"
        );
        let probe = unsafe { libc::kill(pid, 0) };
        let error = std::io::Error::last_os_error();
        assert_eq!(probe, -1, "rg child {pid} still exists");
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "rg child {pid} absence was not confirmed: {error}"
        );
        return;
    }

    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "note.txt", "needle\n");
    let slow_rg = root.path().join("slow-rg.sh");
    std::fs::write(&slow_rg, "#!/bin/sh\nIFS= read -r line || exit 1\nprintf '%s' \"$$\" > \"$ACP_REMOTE_GREP_PID_FILE\"\nexec sleep 10\n").unwrap();
    std::fs::set_permissions(&slow_rg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("remote_grep::remote_search_cancellation_reaps_rg_child")
        .arg("--nocapture")
        .env("ACP_REMOTE_GREP_CANCEL_CHILD", root.path())
        .env("ACP_REMOTE_GREP_PID_FILE", root.path().join("child.pid"))
        .env("RG_BIN_PATH", &slow_rg)
        .kill_on_drop(true);
    let result = tokio::time::timeout(std::time::Duration::from_secs(15), child.output())
        .await
        .expect("isolated cancellation test must finish")
        .unwrap();
    assert!(
        result.status.success(),
        "isolated test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
}

#[tokio::test]
async fn remote_nested_ignore_rules_match_native_precedence() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".gitignore", "*.txt\n!allowed.txt\n");
    write(root.path(), "src/.gitignore", "!local.txt\n");
    write(root.path(), "src/sub/.gitignore", "local.txt\n!deep.txt\n");
    for path in [
        "allowed.txt",
        "root-denied.txt",
        "src/local.txt",
        "src/other.txt",
        "src/sub/local.txt",
        "src/sub/deep.txt",
    ] {
        write(root.path(), path, "needle\n");
    }
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    for path in ["allowed.txt", "src/local.txt", "src/sub/deep.txt"] {
        assert!(
            expected.prompt_text.contains(path) && actual.prompt_text.contains(path),
            "missing {path}: {actual:?}"
        );
    }
    for path in ["root-denied.txt", "src/other.txt", "src/sub/local.txt"] {
        assert!(
            !expected.prompt_text.contains(path) && !actual.prompt_text.contains(path),
            "unexpected {path}: {actual:?}"
        );
        assert!(
            !backend
                .reads
                .lock()
                .unwrap()
                .iter()
                .any(|read| read.ends_with(path)),
            "ignored file was read: {path}"
        );
    }
}

#[tokio::test]
async fn remote_zero_head_limit_still_validates_missing_path() {
    let root = tempfile::tempdir().unwrap();
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle", "path":"missing.txt", "head_limit":0});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(!expected.ok && !actual.ok, "missing path must fail even with zero output limit: native={expected:?}, remote={actual:?}");
    assert!(
        backend.list_count.load(Ordering::SeqCst) > 0,
        "remote must check path existence"
    );
}

#[tokio::test]
async fn remote_gitignore_inside_cwd_is_honored_when_git_root_is_above_cwd() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".gitignore", "parent-hidden.txt\n");
    write(root.path(), "project/.gitignore", "local-hidden.txt\n");
    write(root.path(), "project/visible.txt", "needle\n");
    write(root.path(), "project/parent-hidden.txt", "needle\n");
    write(root.path(), "project/local-hidden.txt", "needle\n");
    let backend = Arc::new(FixtureBackend::from_directory(root.path()));
    let cwd = root.path().join("project");
    let native = ToolContext::new(cwd.clone(), CancellationToken::new());
    // Parent Git discovery requires an explicitly authorized additional root.
    let workspace = tools::WorkspaceIdentity::new(
        "remote-grep-test".into(),
        cwd.clone(),
        vec![root.path().to_path_buf()],
    )
    .unwrap();
    let remote = ToolContext::new(cwd, CancellationToken::new())
        .with_files(backend.clone())
        .with_workspace(workspace);
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        expected.prompt_text.contains("visible.txt") && actual.prompt_text.contains("visible.txt")
    );
    for hidden in ["parent-hidden.txt", "local-hidden.txt"] {
        assert!(
            !expected.prompt_text.contains(hidden) && !actual.prompt_text.contains(hidden),
            "ignored result {hidden} leaked: {actual:?}"
        );
        assert!(
            !backend
                .reads
                .lock()
                .unwrap()
                .iter()
                .any(|read| read.ends_with(hidden)),
            "ignored file was read: {hidden}"
        );
    }
}

#[tokio::test]
async fn remote_cwd_gitignore_works_without_reading_unauthorized_parent() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".gitignore", "parent-hidden.txt\n");
    write(root.path(), "project/.gitignore", "local-hidden.txt\n");
    write(root.path(), "project/visible.txt", "needle\n");
    write(root.path(), "project/parent-hidden.txt", "needle\n");
    write(root.path(), "project/local-hidden.txt", "needle\n");
    let cwd = root.path().join("project");
    // A local Git marker makes the cwd rule effective without parent discovery.
    std::fs::create_dir(cwd.join(".git")).unwrap();
    for declare_cwd in [false, true] {
        let backend = Arc::new(FixtureBackend::from_directory(root.path()));
        let mut remote =
            ToolContext::new(cwd.clone(), CancellationToken::new()).with_files(backend.clone());
        if declare_cwd {
            remote = remote.with_workspace(
                tools::WorkspaceIdentity::new("remote-grep-test".into(), cwd.clone(), vec![])
                    .unwrap(),
            );
        }
        let actual = GrepTool
            .run(&remote, args(serde_json::json!({"pattern":"needle"})))
            .await;
        assert!(actual.ok, "cwd-only search failed: {actual:?}");
        assert!(actual.prompt_text.contains("visible.txt"));
        assert!(
            actual.prompt_text.contains("parent-hidden.txt"),
            "unauthorized parent rules must not affect cwd search"
        );
        assert!(
            !actual.prompt_text.contains("local-hidden.txt"),
            "cwd-local Git ignore rule must remain effective"
        );
        let reads = backend.reads.lock().unwrap();
        assert!(
            reads.iter().all(|path| path.starts_with(&cwd)),
            "cwd search read an unauthorized parent: {reads:?}"
        );
        assert!(
            reads.contains(&cwd.join(".gitignore")),
            "cwd ignore rule was not read"
        );
        assert!(
            !reads.contains(&cwd.join("local-hidden.txt")),
            "ignored local file must be filtered before reading"
        );
        assert!(
            reads.contains(&cwd.join("parent-hidden.txt")),
            "parent rule must not hide a cwd file without authority"
        );
        let lists = backend.lists.lock().unwrap();
        assert!(!lists.is_empty());
        assert!(
            lists.iter().all(|path| path.starts_with(&cwd)),
            "cwd search listed an unauthorized parent: {lists:?}"
        );
    }
}

#[tokio::test]
async fn remote_ignore_category_precedence_matches_native() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join(".git")).unwrap();
    write(root.path(), ".ignore", "hidden.txt\n");
    write(root.path(), "sub/.gitignore", "!hidden.txt\n");
    write(root.path(), "sub/visible.rs", "needle\n");
    write(root.path(), "sub/hidden.txt", "needle\n");
    let (native, remote, backend) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        !expected.prompt_text.contains("hidden.txt") && !actual.prompt_text.contains("hidden.txt"),
        "higher precedence .ignore was bypassed: {actual:?}"
    );
    assert!(
        !backend
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|read| read.ends_with("hidden.txt")),
        "ignored file was read"
    );
}

#[tokio::test]
async fn remote_glob_whitelist_takes_precedence_over_type() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "Cargo.toml", "needle\n");
    write(root.path(), "src.rs", "needle\n");
    let (native, remote, _) = contexts(root.path());
    let input = serde_json::json!({"pattern":"needle", "type":"rust", "glob":"*.toml"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        expected.prompt_text.contains("Cargo.toml") && actual.prompt_text.contains("Cargo.toml"),
        "glob whitelist should override type filter: {actual:?}"
    );
    assert!(!expected.prompt_text.contains("src.rs") && !actual.prompt_text.contains("src.rs"));
}

#[tokio::test]
async fn head_limit_one_keeps_the_first_matching_line() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "note.txt", "before\nneedle\nafter\n");
    write(
        root.path(),
        "two.txt",
        "b1\nneedle-one\na1\nmid\nb2\nneedle-two\na2\n",
    );
    let (native, remote, _) = contexts(root.path());
    for input in [
        serde_json::json!({"pattern":"needle", "path":"note.txt", "head_limit":1}),
        serde_json::json!({"pattern":"needle", "path":"note.txt", "head_limit":1, "context":1}),
    ] {
        let local = GrepTool.run(&native, args(input.clone())).await;
        let remote = GrepTool.run(&remote, args(input.clone())).await;
        assert!(
            local.ok
                && remote.ok
                && local.prompt_text.contains("2:needle")
                && remote.prompt_text.contains("2:needle"),
            "head_limit=1 must retain a matching line: input={input}, native={local:?}, remote={remote:?}"
        );
        assert!(
            !local.prompt_text.contains("Output capped")
                && !remote.prompt_text.contains("Output capped"),
            "single-match file must not falsely report capped: input={input}, native={local:?}, remote={remote:?}"
        );
        if input.get("context").is_some() {
            for side in [&local, &remote] {
                assert!(
                    side.prompt_text.contains("1-before") && side.prompt_text.contains("3-after"),
                    "head_limit=1 with context=1 must keep before and after context: {side:?}"
                );
            }
        }
    }

    let two_input =
        serde_json::json!({"pattern":"needle-", "path":"two.txt", "head_limit":1, "context":1});
    let local_two = GrepTool.run(&native, args(two_input.clone())).await;
    let remote_two = GrepTool.run(&remote, args(two_input)).await;
    for side in [&local_two, &remote_two] {
        assert!(side.ok, "{side:?}");
        assert!(side.prompt_text.contains("1-b1"), "{side:?}");
        assert!(side.prompt_text.contains("2:needle-one"), "{side:?}");
        assert!(side.prompt_text.contains("3-a1"), "{side:?}");
        assert!(!side.prompt_text.contains("needle-two"), "{side:?}");
        assert!(
            side.prompt_text
                .contains("[Output capped at 1 match. Use head_limit=2"),
            "{side:?}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn remote_capped_rg_error_is_not_reported_as_success() {
    if let Ok(root) = std::env::var("ACP_REMOTE_GREP_ERROR_CHILD") {
        let root = PathBuf::from(root);
        let backend = Arc::new(FixtureBackend::from_directory(&root));
        let ctx = ToolContext::new(root, CancellationToken::new()).with_files(backend);
        let result = GrepTool
            .run(
                &ctx,
                args(serde_json::json!({"pattern":"needle", "path":"note.txt", "head_limit":1})),
            )
            .await;
        assert!(
            !result.ok,
            "rg exit 2 must not become capped success: {result:?}"
        );
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "note.txt", "needle\n");
    let fake_rg = root.path().join("error-rg.sh");
    std::fs::write(&fake_rg, "#!/bin/sh\nIFS= read -r line || exit 1\nprintf '<stdin>\\n1:needle\\n2:other\\n'\nprintf 'controlled rg failure\\n' >&2\nexit 2\n").unwrap();
    std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("remote_grep::remote_capped_rg_error_is_not_reported_as_success")
        .arg("--nocapture")
        .env("ACP_REMOTE_GREP_ERROR_CHILD", root.path())
        .env("RG_BIN_PATH", &fake_rg)
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(8), child.output())
        .await
        .expect("isolated rg failure test must finish")
        .unwrap();
    assert!(
        output.status.success(),
        "isolated test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_grep_normal_stdout_eof_does_not_kill_running_rg() {
    if let Ok(root) = std::env::var("ACP_NATIVE_GREP_EOF_CHILD") {
        let root = PathBuf::from(root);
        let pid_file = root.join("rg.pid");
        let release = root.join("release");
        let ctx = ToolContext::new(root, CancellationToken::new());
        let mut search = tokio::spawn(async move {
            GrepTool
                .run(
                    &ctx,
                    args(serde_json::json!({"pattern":"needle", "path":"note.txt"})),
                )
                .await
        });
        let ready = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if pid_file.exists() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        if ready.is_err() {
            search.abort();
            panic!("controlled rg never closed stdout and entered its gate");
        }
        if let Ok(early) =
            tokio::time::timeout(std::time::Duration::from_millis(500), &mut search).await
        {
            panic!("stdout EOF ended or killed rg before the gate was released: {early:?}");
        }
        std::fs::write(release, "released").unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), search)
            .await
            .expect("released rg must finish")
            .unwrap();
        assert!(
            result.ok && result.prompt_text.contains("needle"),
            "{result:?}"
        );
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "note.txt", "needle\n");
    let fake_rg = root.path().join("eof-rg.sh");
    std::fs::write(&fake_rg, "#!/bin/sh\nIFS= read -r line || exit 1\nprintf '<stdin>\\n1:needle\\n'\nexec 1>&-\nprintf '%s' \"$$\" > \"$ACP_NATIVE_GREP_PID\"\ni=0\nwhile [ ! -f \"$ACP_NATIVE_GREP_RELEASE\" ]; do i=$((i+1)); [ \"$i\" -lt 2000000 ] || exit 88; done\nexit 0\n").unwrap();
    std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("remote_grep::native_grep_normal_stdout_eof_does_not_kill_running_rg")
        .arg("--nocapture")
        .env("ACP_NATIVE_GREP_EOF_CHILD", root.path())
        .env("ACP_NATIVE_GREP_PID", root.path().join("rg.pid"))
        .env("ACP_NATIVE_GREP_RELEASE", root.path().join("release"))
        .env("RG_BIN_PATH", &fake_rg)
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(8), child.output())
        .await
        .expect("isolated EOF test must finish")
        .unwrap();
    assert!(
        output.status.success(),
        "isolated test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[tokio::test]
async fn native_grep_capped_stdout_stops_and_reaps_rg() {
    if let Ok(root) = std::env::var("ACP_NATIVE_GREP_CAPPED_CHILD") {
        let root = PathBuf::from(root);
        let ctx = ToolContext::new(root.clone(), CancellationToken::new());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            GrepTool.run(
                &ctx,
                args(serde_json::json!({"pattern":"needle", "path":"note.txt", "head_limit":1})),
            ),
        )
        .await
        .expect("capped rg must be stopped before its 3 second natural exit");
        assert!(
            result.ok
                && result.prompt_text.contains("needle")
                && result.summary.contains("truncated"),
            "{result:?}"
        );
        let pid: libc::pid_t = std::fs::read_to_string(root.join("rg.pid"))
            .unwrap()
            .parse()
            .unwrap();
        let probe = unsafe { libc::kill(pid, 0) };
        let error = std::io::Error::last_os_error();
        assert_eq!(probe, -1, "capped rg child still exists");
        assert_eq!(
            error.raw_os_error(),
            Some(libc::ESRCH),
            "child absence was not confirmed: {error}"
        );
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    write(root.path(), "note.txt", "needle\n");
    let fake_rg = root.path().join("capped-rg.sh");
    std::fs::write(&fake_rg, "#!/bin/sh\nIFS= read -r line || exit 1\nprintf '%s' \"$$\" > \"$ACP_NATIVE_GREP_PID\"\nprintf '<stdin>\\n1:needle\\n2:other\\n'\nexec sleep 3\n").unwrap();
    std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .arg("--exact")
        .arg("remote_grep::native_grep_capped_stdout_stops_and_reaps_rg")
        .arg("--nocapture")
        .env("ACP_NATIVE_GREP_CAPPED_CHILD", root.path())
        .env("ACP_NATIVE_GREP_PID", root.path().join("rg.pid"))
        .env("RG_BIN_PATH", &fake_rg)
        .kill_on_drop(true);
    let output = tokio::time::timeout(std::time::Duration::from_secs(8), child.output())
        .await
        .expect("isolated capped test must finish")
        .unwrap();
    assert!(
        output.status.success(),
        "isolated test failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn remote_gitignore_applies_when_parent_is_explicit_additional_root() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    std::fs::create_dir(parent.join(".git")).unwrap();
    write(parent, ".gitignore", "parent-hidden.txt\n");
    write(parent, "project/.gitignore", "local-hidden.txt\n");
    write(parent, "project/visible.txt", "needle\n");
    write(parent, "project/parent-hidden.txt", "needle\n");
    write(parent, "project/local-hidden.txt", "needle\n");
    let backend = Arc::new(FixtureBackend::from_directory(parent));
    let cwd = parent.join("project");
    let workspace = tools::WorkspaceIdentity::new(
        "remote-grep-test".into(),
        cwd.clone(),
        vec![parent.to_path_buf()],
    )
    .unwrap();
    let native = ToolContext::new(cwd.clone(), CancellationToken::new());
    let remote = ToolContext::new(cwd, CancellationToken::new())
        .with_files(backend.clone())
        .with_workspace(workspace);
    let input = serde_json::json!({"pattern":"needle"});
    let expected = GrepTool.run(&native, args(input.clone())).await;
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        expected.ok && actual.ok,
        "native={expected:?}, remote={actual:?}"
    );
    assert!(
        expected.prompt_text.contains("visible.txt") && actual.prompt_text.contains("visible.txt")
    );
    for hidden in ["parent-hidden.txt", "local-hidden.txt"] {
        assert!(
            !expected.prompt_text.contains(hidden) && !actual.prompt_text.contains(hidden),
            "ignored match {hidden} was returned: {actual:?}"
        );
        assert!(
            !backend
                .reads
                .lock()
                .unwrap()
                .iter()
                .any(|path| path.ends_with(hidden)),
            "ignored file was read before filtering: {hidden}"
        );
    }
    assert!(
        backend
            .lists
            .lock()
            .unwrap()
            .iter()
            .all(|path| path.starts_with(parent)),
        "ancestry lookup escaped the declared additional root"
    );
}

#[tokio::test]
async fn remote_search_path_outside_declared_scope_does_not_touch_backend() {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "workspace/visible.txt", "needle\n");
    write(dir.path(), "outside/secret.txt", "needle\n");
    let backend = Arc::new(FixtureBackend::from_directory(dir.path()));
    let cwd = dir.path().join("workspace");
    let scope =
        tools::WorkspaceIdentity::new("remote-grep-test".into(), cwd.clone(), vec![]).unwrap();
    let remote = ToolContext::new(cwd, CancellationToken::new())
        .with_files(backend.clone())
        .with_workspace(scope);
    let input =
        serde_json::json!({"pattern":"needle", "path":dir.path().join("outside/secret.txt")});
    let actual = GrepTool.run(&remote, args(input)).await;
    assert!(
        !actual.ok,
        "out of scope search unexpectedly succeeded: {actual:?}"
    );
    assert!(
        backend.reads.lock().unwrap().is_empty(),
        "out of scope search reached backend read"
    );
    assert!(
        backend.lists.lock().unwrap().is_empty(),
        "out of scope search reached backend listing"
    );
}

#[tokio::test]
async fn remote_parent_listing_rejects_outside_git_entry_before_ignore_reads() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path();
    write(parent, ".gitignore", "hidden.txt\n");
    write(parent, "project/hidden.txt", "needle\n");
    let mut fixture = FixtureBackend::from_directory(parent);
    fixture.dirs.get_mut(parent).unwrap().push(DirectoryEntry {
        path: parent.parent().unwrap().join(".git"),
        kind: DirectoryEntryKind::Directory,
    });
    let backend = Arc::new(fixture);
    let cwd = parent.join("project");
    let workspace = tools::WorkspaceIdentity::new(
        "remote-grep-test".into(),
        cwd.clone(),
        vec![parent.to_path_buf()],
    )
    .unwrap();
    let remote = ToolContext::new(cwd, CancellationToken::new())
        .with_files(backend.clone())
        .with_workspace(workspace);
    let actual = GrepTool
        .run(&remote, args(serde_json::json!({"pattern":"needle"})))
        .await;
    assert!(
        !actual.ok,
        "malformed parent listing was accepted: {actual:?}"
    );
    let reads = backend.reads.lock().unwrap();
    assert!(
        !reads
            .iter()
            .any(|path| path.ends_with(".gitignore") || path.ends_with("hidden.txt")),
        "malformed parent listing reached rule or file reads: {reads:?}"
    );
}

#[tokio::test]
async fn remote_directory_path_budget_is_checked_before_ignore_file_reads() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join(".git")).unwrap();
    write(dir.path(), ".gitignore", "ignored.txt\n");
    let mut fixture = FixtureBackend::from_directory(dir.path());
    let huge_name = "x".repeat(16 * 1024 * 1024 + 1);
    fixture
        .dirs
        .get_mut(dir.path())
        .unwrap()
        .push(DirectoryEntry {
            path: dir.path().join(huge_name),
            kind: DirectoryEntryKind::File,
        });
    let backend = Arc::new(fixture);
    let ctx = ToolContext::new(dir.path().to_path_buf(), CancellationToken::new())
        .with_files(backend.clone());
    let actual = GrepTool
        .run(&ctx, args(serde_json::json!({"pattern":"needle"})))
        .await;
    assert!(
        !actual.ok && actual.prompt_text.contains("path byte limit"),
        "{actual:?}"
    );
    let reads = backend.reads.lock().unwrap();
    assert!(
        !reads
            .iter()
            .any(|path| path.ends_with(".gitignore") || path.ends_with(".git/info/exclude")),
        "directory path budget must be checked before ignore files are read: {} reads",
        reads.len()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn remote_grep_missing_anchor_uses_lexical_display_path_without_following_host_symlinks() {
    struct MissingAnchorBackend {
        entry_path: PathBuf,
    }

    #[async_trait]
    impl FileBackend for MissingAnchorBackend {
        fn authority(&self) -> String {
            "remote-host".to_string()
        }
        async fn resolve(
            &self,
            path: &Path,
            _: FileIntent,
            _: &BackendOperationContext,
        ) -> BackendResult<PathIdentity> {
            Ok(PathIdentity {
                authority: self.authority(),
                namespace: "remote-host".into(),
                logical_path: path.to_path_buf(),
                verified: "v1".into(),
            })
        }
        async fn list_dir(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<Vec<DirectoryEntry>> {
            Ok(vec![DirectoryEntry {
                path: self.entry_path.clone(),
                kind: DirectoryEntryKind::File,
            }])
        }
        async fn read_text(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<TextSnapshot> {
            Ok(TextSnapshot::Missing)
        }
        async fn write_text(
            &self,
            _: &PathIdentity,
            _: &str,
            _: WritePrecondition,
            _: &BackendOperationContext,
        ) -> BackendResult<WriteReceipt> {
            Err(BackendError::unsupported("write"))
        }
        async fn read_binary(
            &self,
            _: &PathIdentity,
            _: &BackendOperationContext,
        ) -> BackendResult<Vec<u8>> {
            Err(BackendError::unsupported("bin"))
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let real = tmp.path().join("real");
    let link = tmp.path().join("link");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::write(real.join("note.txt"), "needle\n").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let workspace =
        tools::WorkspaceIdentity::new("remote-host".into(), link.clone(), vec![real.clone()])
            .unwrap();
    let ctx = ToolContext::new(link.clone(), CancellationToken::new())
        .with_files(Arc::new(MissingAnchorBackend {
            entry_path: real.join("note.txt"),
        }))
        .with_workspace(workspace);
    let actual = GrepTool
        .run(
            &ctx,
            args(serde_json::json!({
                "pattern": "needle",
                "path": real.to_string_lossy().to_string()
            })),
        )
        .await;
    assert!(!actual.ok);
    assert!(
        actual.prompt_text.contains("/real/note.txt")
            && !actual.prompt_text.contains("failed to read note.txt"),
        "expected lexical /real/note.txt without symlink alias collapse, got: {}",
        actual.prompt_text
    );
}
