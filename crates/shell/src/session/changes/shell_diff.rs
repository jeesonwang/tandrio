use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;
use tools::{
    open_regular_nofollow, ReadGuardPhase, ReadPathGuard, ShellChangeObservation, ShellWrite,
    ShellWritePlan, ToolContext,
};

use super::turn_diff::{ObservedChange, TurnDiff};
use super::{lexical, parts_under, snap_from_bytes, ChangesLedger, RawSnap, VERSION_BUDGET};

const MAX_TARGETS: usize = 64;

/// Invalidate shell evidence when another observed writer overlaps it.
#[derive(Default)]
pub(super) struct ShellDiffFence {
    state: Arc<Mutex<FenceState>>,
}

#[derive(Default)]
struct FenceState {
    epoch: u64,
    active: usize,
}

impl ShellDiffFence {
    fn enter(&self) -> BashScanGuard {
        let mut state = lock(&self.state);
        let epoch = if state.active == 0 {
            Some(state.epoch)
        } else {
            state.epoch = state.epoch.wrapping_add(1);
            None
        };
        state.active += 1;
        BashScanGuard {
            state: Arc::clone(&self.state),
            epoch,
        }
    }

    pub(super) fn note_file_write(&self) {
        let mut state = lock(&self.state);
        if state.active > 0 {
            state.epoch = state.epoch.wrapping_add(1);
        }
    }
}

struct BashScanGuard {
    state: Arc<Mutex<FenceState>>,
    epoch: Option<u64>,
}

impl BashScanGuard {
    fn uncontended(&self) -> bool {
        self.epoch == Some(lock(&self.state).epoch)
    }
}

impl Drop for BashScanGuard {
    fn drop(&mut self) {
        lock(&self.state).active -= 1;
    }
}

fn lock(state: &Mutex<FenceState>) -> MutexGuard<'_, FenceState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) async fn capture(
    ledger: Arc<ChangesLedger>,
    ctx: &ToolContext,
    cwd: &Path,
    writes: Option<ShellWritePlan>,
) -> Option<Box<dyn ShellChangeObservation>> {
    let turn = ledger.turn_diff.capture(ctx)?;
    let fence = ledger.shell_scans.enter();
    let writing = ledger.lock().pending.values().any(|write| {
        write
            .cancel
            .as_ref()
            .is_some_and(|cancel| !cancel.is_cancelled())
    });
    let baseline = match writes {
        Some(plan) if plan.complete && fence.uncontended() && !writing => {
            let scope = WorkspaceScope::new(&ledger, ctx);
            let cwd = cwd.to_path_buf();
            let cancel = ctx.cancel.clone();
            tokio::task::spawn_blocking(move || {
                scope.map(|scope| scope.baseline(&cwd, plan, &cancel))
            })
            .await
            .ok()
            .flatten()
        }
        _ => None,
    };
    Some(Box::new(BashObservation {
        ledger,
        turn,
        fence,
        baseline,
    }))
}

struct BashObservation {
    ledger: Arc<ChangesLedger>,
    turn: Arc<TurnDiff>,
    fence: BashScanGuard,
    baseline: Option<ShellBaseline>,
}

#[async_trait]
impl ShellChangeObservation for BashObservation {
    async fn finish(self: Box<Self>, exit_code: Option<i32>) {
        let Self {
            ledger,
            turn,
            fence,
            baseline,
        } = *self;
        let result = match baseline {
            Some(baseline) if exit_code == Some(baseline.expected_exit) && fence.uncontended() => {
                tokio::task::spawn_blocking(move || baseline.verify())
                    .await
                    .ok()
            }
            _ => None,
        };
        let (changes, complete) = result.filter(|_| fence.uncontended()).unwrap_or_default();
        drop(fence);
        ledger.record_turn_changes(turn, changes, complete).await;
    }
}

struct ShellBaseline {
    root: PathBuf,
    targets: Vec<FileWriteEvidence>,
    complete: bool,
    expected_exit: i32,
}

struct FileWriteEvidence {
    path: String,
    before: Option<Vec<u8>>,
    expected: Vec<u8>,
}

impl ShellBaseline {
    fn verify(self) -> (Vec<ObservedChange>, bool) {
        let mut complete = self.complete;
        let mut changes = Vec::new();
        for target in self.targets {
            // A shell redirect is evidence for this path. Publish a delta only
            // if the resulting bytes also match the command's literal output.
            match read_target(&self.root, &target.path) {
                Some(Some(after)) if after == target.expected => {
                    if target.before.as_deref() != Some(after.as_slice()) {
                        changes.push((
                            target.path,
                            target.before.map_or(RawSnap::Absent, snap_from_bytes),
                            snap_from_bytes(after),
                        ));
                    }
                }
                _ => complete = false,
            }
        }
        (changes, complete)
    }
}

struct WorkspaceScope {
    root: PathBuf,
    lexical_root: PathBuf,
    read_guard: Option<ReadPathGuard>,
    read_phase: ReadGuardPhase,
    session_path: Option<PathBuf>,
    artifacts: Vec<PathBuf>,
}

impl WorkspaceScope {
    fn new(ledger: &ChangesLedger, ctx: &ToolContext) -> Option<Self> {
        if !ctx.is_local_native_file_io()
            || ctx.workspace.as_ref().is_some_and(|workspace| {
                !tools::path_within_roots(&ledger.cwd_canon, workspace.roots())
            })
        {
            return None;
        }
        let session_path = ledger.lock().store.as_ref().map(|store| {
            let path = lexical(&store.session_path);
            match path.strip_prefix(&ledger.cwd_lex) {
                Ok(relative) => ledger.cwd_canon.join(relative),
                Err(_) => path,
            }
        });
        let artifacts = session_path.as_ref().map_or_else(Vec::new, |path| {
            let mut paths = chat::session_artifact_paths(path).to_vec();
            paths.push(chat::image_dir_for(path));
            if let (Some(parent), Some(stem)) = (path.parent(), path.file_stem()) {
                paths.push(parent.join("subagents").join(stem));
            }
            paths
        });
        Some(Self {
            root: ledger.cwd_canon.clone(),
            lexical_root: ledger.cwd_lex.clone(),
            read_guard: ctx.read_guard.clone(),
            read_phase: ctx.read_phase.clone(),
            session_path,
            artifacts,
        })
    }

    fn baseline(
        self,
        cwd: &Path,
        plan: ShellWritePlan,
        cancel: &CancellationToken,
    ) -> ShellBaseline {
        let mut targets = Vec::new();
        let mut complete = plan.complete;
        let mut paths = BTreeMap::<String, Vec<ShellWrite>>::new();
        if std::fs::canonicalize(&self.lexical_root).ok().as_ref() != Some(&self.root) {
            return ShellBaseline {
                root: self.root,
                targets,
                complete: false,
                expected_exit: plan.expected_exit,
            };
        }
        let cwd = std::fs::canonicalize(cwd).ok();
        for write in plan.writes {
            match self.target(cwd.as_deref(), &write.path) {
                Ok(Some(key)) => paths.entry(key).or_default().push(write),
                Ok(None) => {}
                Err(()) => complete = false,
            }
        }
        if paths.len() > MAX_TARGETS {
            return ShellBaseline {
                root: self.root,
                targets,
                complete: false,
                expected_exit: plan.expected_exit,
            };
        }
        for (key, writes) in paths {
            if cancel.is_cancelled() {
                complete = false;
                break;
            }
            let Some(before) = read_target(&self.root, &key) else {
                complete = false;
                continue;
            };
            let Some(expected) = expected_bytes(before.as_deref(), writes) else {
                complete = false;
                continue;
            };
            targets.push(FileWriteEvidence {
                path: key,
                before,
                expected,
            });
        }
        ShellBaseline {
            root: self.root,
            targets,
            complete,
            expected_exit: plan.expected_exit,
        }
    }

    fn target(&self, cwd: Option<&Path>, target: &Path) -> Result<Option<String>, ()> {
        // Reject ".." before lexical normalization. A symlink in an earlier
        // component can give "link/../file" a different physical destination.
        let raw_target = target.as_os_str().as_encoded_bytes();
        if raw_target.ends_with(b"/")
            || raw_target.ends_with(b"/.")
            || target.components().any(|part| part == Component::ParentDir)
        {
            return Err(());
        }
        let path = if target.is_absolute() {
            lexical(target)
        } else {
            lexical(&cwd.ok_or(())?.join(target))
        };
        let path = match path.strip_prefix(&self.lexical_root) {
            Ok(relative) => self.root.join(relative),
            Err(_) => path,
        };
        if !path.starts_with(&self.root) || self.is_session_artifact(&path) {
            return Ok(None);
        }
        if self
            .read_guard
            .as_ref()
            .is_some_and(|guard| guard.blocks_read(&path, &self.read_phase))
        {
            return Err(());
        }
        let key = parts_under(&path, &self.root).ok_or(())?.join("/");
        Ok(Some(key))
    }

    fn is_session_artifact(&self, path: &Path) -> bool {
        self.artifacts
            .iter()
            .any(|artifact| path.starts_with(artifact))
            || self.session_path.as_ref().is_some_and(|session| {
                path.parent() == session.parent()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .zip(session.file_name().and_then(|name| name.to_str()))
                        .is_some_and(|(file, name)| {
                            file.strip_prefix(name)
                                .is_some_and(|suffix| suffix.starts_with('.'))
                        })
            })
    }
}

fn read_target(root: &Path, key: &str) -> Option<Option<Vec<u8>>> {
    let path = root.join(key);
    let file = match open_regular_nofollow(root, &path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(None),
        Err(_) => return None,
    };
    let metadata = file.metadata().ok()?;
    #[cfg(unix)]
    if metadata.nlink() != 1 {
        return None;
    }
    if metadata.len() > VERSION_BUDGET as u64 || !is_opened_path(&file, &path) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(VERSION_BUDGET as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= VERSION_BUDGET).then_some(Some(bytes))
}

/// A different spelling can reach the same file on a case-insensitive mount.
#[cfg(target_os = "macos")]
fn is_opened_path(file: &std::fs::File, path: &Path) -> bool {
    use std::os::fd::AsRawFd;

    let mut bytes = [0u8; libc::PATH_MAX as usize];
    // F_GETPATH reads the current name of this live fd and writes at most PATH_MAX bytes.
    let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, bytes.as_mut_ptr()) };
    result == 0
        && bytes.split(|&byte| byte == 0).next() == Some(path.as_os_str().as_encoded_bytes())
}

#[cfg(target_os = "linux")]
fn is_opened_path(file: &std::fs::File, path: &Path) -> bool {
    use std::os::fd::AsRawFd;

    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd())).is_ok_and(|name| name == path)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn is_opened_path(_file: &std::fs::File, _path: &Path) -> bool {
    false
}

fn expected_bytes(before: Option<&[u8]>, writes: Vec<ShellWrite>) -> Option<Vec<u8>> {
    let mut expected = before.unwrap_or_default().to_vec();
    for write in writes {
        if !write.append {
            expected.clear();
        }
        if expected.len().saturating_add(write.bytes.len()) > VERSION_BUDGET {
            return None;
        }
        expected.extend(write.bytes);
    }
    Some(expected)
}
