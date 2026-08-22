use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use serde::Deserialize;

use crate::anchored::{open_snapshot_nofollow, unlink_nofollow, SnapshotOpen};
use crate::paths::resolve_path;
use crate::tool::{permission_denied, CaptureStatus, Tool, ToolContext, ToolRunResult};

const MAX_RESTORABLE_BYTES: usize = 1024 * 1024;
const DELETE_REFUSED: &str = "delete refused: a restorable before snapshot could not be captured";

#[derive(Debug, Deserialize)]
pub struct DeleteFileArgs {
    pub path: String,
}

pub struct DeleteFileTool;

#[async_trait]
impl Tool for DeleteFileTool {
    type Args = DeleteFileArgs;
    type Output = ToolRunResult;

    fn id(&self) -> &'static str {
        "delete_file"
    }

    fn description(&self) -> &'static str {
        "Delete a text file. Refuses directories, symlinks, and files larger than 1 MiB."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" }
            },
            "required": ["path"]
        })
    }

    async fn run(&self, ctx: &ToolContext, args: Self::Args) -> Self::Output {
        let path = resolve_path(&ctx.cwd, &args.path);
        if let Some(guard) = ctx.write_guard.as_ref() {
            if let Err(reason) = guard.check(&path) {
                return permission_denied(&reason);
            }
        }
        if let Some(observer) = ctx.snapshot.as_ref() {
            let captured = observer.capture_before(&ctx.cwd, &args.path);
            if !matches!(
                captured,
                CaptureStatus::Captured { existed: true }
                    | CaptureStatus::AlreadyCaptured { existed: true }
            ) {
                return refused(DELETE_REFUSED);
            }
        }
        let snapshot_root = ctx
            .write_guard
            .as_ref()
            .and_then(|guard| guard.write_root(&path))
            .unwrap_or_else(|| ctx.cwd.clone());
        if let Err(reason) = ensure_restorable_regular_file(&snapshot_root, &path) {
            return refused(&reason);
        }

        let unlink_result =
            if let Some(root) = ctx.write_guard.as_ref().and_then(|g| g.write_root(&path)) {
                unlink_nofollow(&root, &path)
            } else if ctx
                .write_guard
                .as_ref()
                .is_some_and(|g| !g.enforces_boundary())
            {
                std::fs::remove_file(&path)
            } else {
                unlink_nofollow(&ctx.cwd, &path)
            };
        if let Err(err) = unlink_result {
            return ToolRunResult {
                ok: false,
                prompt_text: format!("failed to delete {}: {err}", path.display()),
                summary: "delete_file failed".into(),
            };
        }

        ToolRunResult {
            ok: true,
            prompt_text: format!("deleted {}", args.path),
            summary: format!("deleted {}", args.path),
        }
    }
}

fn refused(reason: &str) -> ToolRunResult {
    ToolRunResult {
        ok: false,
        prompt_text: reason.to_string(),
        summary: "delete_file refused".into(),
    }
}

fn ensure_restorable_regular_file(root: &Path, path: &Path) -> Result<(), String> {
    let mut file = match open_snapshot_nofollow(root, path) {
        Ok(SnapshotOpen::File(file)) => file,
        Ok(SnapshotOpen::Absent) => {
            return Err(DELETE_REFUSED.into());
        }
        Ok(SnapshotOpen::Unsupported(reason)) => {
            return Err(format!("delete refused: {reason}"));
        }
        Err(error) => {
            return Err(format!("delete refused: {error}"));
        }
    };
    let meta = file
        .metadata()
        .map_err(|error| format!("delete refused: {error}"))?;
    if !meta.is_file() {
        return Err("delete refused: not a regular file".into());
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_RESTORABLE_BYTES + 1));
    file.by_ref()
        .take((MAX_RESTORABLE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("delete refused: {error}"))?;
    if bytes.len() > MAX_RESTORABLE_BYTES {
        return Err("delete refused: file exceeds 1 MiB".into());
    }
    if std::str::from_utf8(&bytes).is_err() {
        return Err("delete refused: file is not UTF-8".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::{PermissionPolicy, SessionPolicy, WritePathGuard};
    use crate::tool::{CaptureStatus, SnapshotObserver, Tool};
    use std::path::Path;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct FixedObserver {
        status: CaptureStatus,
    }

    impl SnapshotObserver for FixedObserver {
        fn capture_before(&self, _cwd: &Path, _raw_path: &str) -> CaptureStatus {
            self.status
        }
    }

    fn ctx_at(
        dir: &tempfile::TempDir,
        observer: Option<Arc<dyn SnapshotObserver>>,
        write_guard: Option<WritePathGuard>,
    ) -> ToolContext {
        ToolContext {
            cwd: dir.path().to_path_buf(),
            cancel: CancellationToken::new(),
            output: None,
            read_guard: None,
            read_phase: crate::rules::ReadGuardPhase::Preview,
            write_guard,
            snapshot: observer,
        }
    }

    fn bounded_session(_dir: &tempfile::TempDir) -> SessionPolicy {
        SessionPolicy {
            policy: PermissionPolicy::default(),
            writable_roots: vec![],
            enforce_workspace_boundary: true,
            bash_enforcement: crate::rules::BashEnforcement::Unrestricted,
            sandbox_available: false,
        }
    }

    fn existed_observer() -> Arc<dyn SnapshotObserver> {
        Arc::new(FixedObserver {
            status: CaptureStatus::Captured { existed: true },
        })
    }

    #[tokio::test]
    async fn delete_file_requires_restorable_snapshot_and_safe_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "hello").unwrap();
        let session = bounded_session(&dir);
        let ctx = ctx_at(
            &dir,
            Some(existed_observer()),
            Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
        );
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "note.txt".into(),
                },
            )
            .await;
        assert!(out.ok, "{}", out.prompt_text);
        assert!(!target.exists());

        let large = dir.path().join("big.txt");
        std::fs::write(&large, vec![b'a'; MAX_RESTORABLE_BYTES + 1]).unwrap();
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "big.txt".into(),
                },
            )
            .await;
        assert!(!out.ok);
        assert!(large.exists());

        let binary = dir.path().join("bin.txt");
        std::fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "bin.txt".into(),
                },
            )
            .await;
        assert!(!out.ok);
        assert!(binary.exists());

        let nested = dir.path().join("subdir");
        std::fs::create_dir(&nested).unwrap();
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "subdir".into(),
                },
            )
            .await;
        assert!(!out.ok);
        assert!(nested.exists());

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            let sentinel = outside.path().join("leaked.txt");
            std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(&sentinel, &link).unwrap();
            let out = DeleteFileTool
                .run(
                    &ctx,
                    DeleteFileArgs {
                        path: "link.txt".into(),
                    },
                )
                .await;
            assert!(!out.ok);
            assert!(link.exists());
            assert_eq!(
                std::fs::read_to_string(&sentinel).unwrap(),
                "OUTSIDE-SECRET"
            );

            let escaped = outside.path().join("escape.txt");
            std::fs::write(&escaped, "keep").unwrap();
            let out = DeleteFileTool
                .run(
                    &ctx,
                    DeleteFileArgs {
                        path: escaped.to_string_lossy().into_owned(),
                    },
                )
                .await;
            assert!(!out.ok);
            assert_eq!(std::fs::read_to_string(&escaped).unwrap(), "keep");
        }
    }

    #[tokio::test]
    async fn delete_file_refuses_when_snapshot_is_not_restorable() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "hello").unwrap();
        let session = bounded_session(&dir);
        let ctx = ctx_at(
            &dir,
            Some(Arc::new(FixedObserver {
                status: CaptureStatus::Tainted,
            })),
            Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
        );
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "note.txt".into(),
                },
            )
            .await;
        assert!(!out.ok);
        assert!(out.prompt_text.contains("delete refused"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_file_parent_swap_before_unlink_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let inside = dir.path().join("inside");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("note.txt"), "inside").unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&inside, &alias).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("note.txt");
        std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();

        let alias_for_hook = alias.clone();
        let outside_for_hook = outside.path().to_path_buf();
        crate::anchored::fault::set_before_unlink_for(
            dir.path().join("alias/note.txt"),
            move || {
                std::fs::remove_file(&alias_for_hook).unwrap();
                std::os::unix::fs::symlink(&outside_for_hook, &alias_for_hook).unwrap();
            },
        );

        let session = bounded_session(&dir);
        let ctx = ctx_at(
            &dir,
            Some(existed_observer()),
            Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
        );
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "alias/note.txt".into(),
                },
            )
            .await;
        assert!(!out.ok, "{}", out.prompt_text);
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "OUTSIDE-SECRET"
        );
        assert!(inside.join("note.txt").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_file_leaf_swap_before_unlink_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("note.txt");
        std::fs::write(&target, "hello").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("leaked.txt");
        std::fs::write(&sentinel, "OUTSIDE-SECRET").unwrap();

        let target_for_hook = target.clone();
        let sentinel_for_hook = sentinel.clone();
        crate::anchored::fault::set_before_unlink_for(target.clone(), move || {
            std::fs::remove_file(&target_for_hook).unwrap();
            std::os::unix::fs::symlink(&sentinel_for_hook, &target_for_hook).unwrap();
        });

        let session = bounded_session(&dir);
        let ctx = ctx_at(
            &dir,
            Some(existed_observer()),
            Some(WritePathGuard::from_policy(
                &session,
                dir.path().to_path_buf(),
            )),
        );
        let out = DeleteFileTool
            .run(
                &ctx,
                DeleteFileArgs {
                    path: "note.txt".into(),
                },
            )
            .await;
        assert!(!out.ok, "{}", out.prompt_text);
        assert_eq!(
            std::fs::read_to_string(&sentinel).unwrap(),
            "OUTSIDE-SECRET"
        );
        assert!(
            target
                .symlink_metadata()
                .is_ok_and(|meta| meta.file_type().is_symlink()),
            "fail closed must not unlink the swapped leaf"
        );
    }
}
