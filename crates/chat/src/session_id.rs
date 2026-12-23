use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use protocol::WorkspaceIdentity;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::persist;
use crate::ChatResult;

/// Trusted storage root. Native callers pass the home directory; an assembler
/// may pass another root without changing process `HOME`.
#[derive(Clone, Debug)]
pub struct SessionStorageLayout {
    pub root: PathBuf,
}

impl SessionStorageLayout {
    /// Same directory `sessions_dir` would use when `self.root` is the home.
    pub fn session_dir(&self, workspace: &WorkspaceIdentity) -> ChatResult<PathBuf> {
        let hash = workspace_hash(workspace)?;
        Ok(self.root.join(".tandrio").join("sessions").join(hash))
    }
}

pub fn create_session(
    layout: &SessionStorageLayout,
    workspace: &WorkspaceIdentity,
) -> ChatResult<(String, PathBuf)> {
    let dir = layout.session_dir(workspace)?;
    persist::ensure_private_session_dir(&dir)?;
    let (id, path) = create_session_file(&dir)?;
    crate::catalog::write_session_manifest(&path, workspace, false)?;
    Ok((id, path))
}

pub fn cwd_hash(cwd: &Path) -> io::Result<String> {
    let canonical = cwd.canonicalize()?;
    let utf8 = canonical
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cwd is not valid UTF-8"))?;
    let digest = Sha256::digest(utf8.as_bytes());
    Ok(digest.iter().take(8).map(|b| format!("{b:02x}")).collect())
}

/// Storage authority is the namespace and primary root; additional roots only
/// describe access. Native/local retain the historical canonical cwd hash.
pub fn workspace_hash(workspace: &WorkspaceIdentity) -> io::Result<String> {
    let namespace = workspace.namespace();
    if namespace.is_empty() || namespace.chars().any(char::is_control) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid workspace namespace",
        ));
    }
    let cwd = workspace
        .roots()
        .first()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "workspace has no directory"))?;
    if matches!(namespace, "native" | "local") {
        return cwd_hash(cwd);
    }
    let utf8 = cwd
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cwd is not valid UTF-8"))?;
    let mut digest = Sha256::new();
    digest.update(b"nanobuild.workspace.v1\0");
    digest.update((namespace.len() as u64).to_be_bytes());
    digest.update(namespace.as_bytes());
    digest.update((utf8.len() as u64).to_be_bytes());
    digest.update(utf8.as_bytes());
    Ok(digest
        .finalize()
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect())
}

pub fn sessions_dir(home: &Path, cwd: &Path) -> io::Result<PathBuf> {
    Ok(home.join(".tandrio").join("sessions").join(cwd_hash(cwd)?))
}

pub fn create_session_file(dir: &Path) -> io::Result<(String, PathBuf)> {
    create_session_file_with(dir, Uuid::now_v7)
}

fn create_session_file_with(
    dir: &Path,
    mut next_id: impl FnMut() -> Uuid,
) -> io::Result<(String, PathBuf)> {
    loop {
        let id = next_id().to_string();
        let path = dir.join(format!("{id}.jsonl"));
        match persist::open_private_create_new_sync(&path) {
            Ok(_) => return Ok((id, path)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn latest_session_path(dir: &Path) -> io::Result<Option<PathBuf>> {
    Ok(list_session_paths(dir)?
        .into_iter()
        .find(|path| crate::session_preview::first_user_preview(path).is_some()))
}

/// Returns the newest interactive or legacy root session path in `dir` that passes
/// strict resume inspection for bare `--resume`, skipping `headless` and `NoValidUserTurn` logs.
///
/// Unreadable interactive/legacy candidates fail closed with an explicit `--resume <id>` error,
/// while logs deleted concurrently during enumeration are ignored.
pub fn latest_interactive_session_path(dir: &Path) -> crate::ChatResult<Option<PathBuf>> {
    for path in list_session_paths(dir)? {
        match crate::inspect_resume_candidate(&path, true) {
            None | Some(crate::ResumeEligibility::NoValidUserTurn) => continue,
            Some(crate::ResumeEligibility::Resumable(_)) => return Ok(Some(path)),
            Some(crate::ResumeEligibility::Unreadable(crate::ChatError::Io(err)))
                if err.kind() == io::ErrorKind::NotFound =>
            {
                continue;
            }
            Some(crate::ResumeEligibility::Unreadable(err)) => {
                let id =
                    crate::session_file_id(&path).unwrap_or_else(|| path.display().to_string());
                return Err(crate::ChatError::PersistenceFailed(format!(
                    "latest interactive session `{id}` is unreadable ({err}); pass `--resume <id>` to select a specific session"
                )));
            }
        }
    }
    Ok(None)
}

/// Human relative time for session picker rows.
pub fn format_time_ago(modified: SystemTime, now: SystemTime) -> String {
    let Ok(elapsed) = now.duration_since(modified) else {
        return "just now".into();
    };
    let secs = elapsed.as_secs();
    if secs < 60 {
        "just now".into()
    } else if secs < 3_600 {
        format!("{}m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{}h ago", secs / 3_600)
    } else {
        let days = secs / 86_400;
        if days < 30 {
            format!("{days}d ago")
        } else {
            format!("{}mo ago", days / 30)
        }
    }
}

/// Newest first, with cooperative cancellation between directory entries.
/// Same ranking as [`latest_session_path`]: mtime (ms), then filename.
pub fn list_session_paths_cancellable(
    dir: &Path,
    should_cancel: &mut impl FnMut() -> bool,
) -> io::Result<crate::persist::ScanOutcome<Vec<PathBuf>>> {
    if should_cancel() {
        return Ok(crate::persist::ScanOutcome::Cancelled);
    }
    let entries = match scan_session_entries_cancellable(dir, should_cancel)? {
        crate::persist::ScanOutcome::Completed(entries) => entries,
        crate::persist::ScanOutcome::Cancelled => {
            return Ok(crate::persist::ScanOutcome::Cancelled);
        }
    };
    if should_cancel() {
        return Ok(crate::persist::ScanOutcome::Cancelled);
    }
    let mut ranked = entries.into_iter().map(rank_session).collect::<Vec<_>>();
    ranked.sort();
    ranked.reverse();
    if should_cancel() {
        return Ok(crate::persist::ScanOutcome::Cancelled);
    }
    Ok(crate::persist::ScanOutcome::Completed(
        ranked.into_iter().map(|(_, _, path)| path).collect(),
    ))
}

/// Newest first. Same ranking as `latest_session_path`: mtime (ms), then filename.
pub fn list_session_paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match list_session_paths_cancellable(dir, &mut || false)? {
        crate::persist::ScanOutcome::Completed(paths) => Ok(paths),
        crate::persist::ScanOutcome::Cancelled => {
            unreachable!("non-cancellable directory scan cannot cancel")
        }
    }
}

fn scan_session_entries_cancellable(
    dir: &Path,
    should_cancel: &mut impl FnMut() -> bool,
) -> io::Result<crate::persist::ScanOutcome<Vec<(PathBuf, SystemTime)>>> {
    if should_cancel() {
        return Ok(crate::persist::ScanOutcome::Cancelled);
    }
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => {
            if should_cancel() {
                return Ok(crate::persist::ScanOutcome::Cancelled);
            }
            rd
        }
        Err(_) if should_cancel() => return Ok(crate::persist::ScanOutcome::Cancelled),
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Ok(crate::persist::ScanOutcome::Completed(Vec::new()));
        }
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    for ent in read_dir {
        if should_cancel() {
            return Ok(crate::persist::ScanOutcome::Cancelled);
        }
        let ent = match ent {
            Ok(ent) => ent,
            Err(_) if should_cancel() => return Ok(crate::persist::ScanOutcome::Cancelled),
            Err(e) => return Err(e),
        };
        if should_cancel() {
            return Ok(crate::persist::ScanOutcome::Cancelled);
        }
        match read_session_entry(ent) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(_) if should_cancel() => return Ok(crate::persist::ScanOutcome::Cancelled),
            Err(e) => return Err(e),
        }
        if should_cancel() {
            return Ok(crate::persist::ScanOutcome::Cancelled);
        }
    }
    Ok(crate::persist::ScanOutcome::Completed(entries))
}

fn read_session_entry(ent: std::fs::DirEntry) -> io::Result<Option<(PathBuf, SystemTime)>> {
    let path = ent.path();
    if !is_session_jsonl(&path) {
        return Ok(None);
    }
    // A transaction may retire a history after read_dir yielded it.
    // That entry is absent from this snapshot; other I/O failures remain errors.
    let metadata = match ent.metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some((path, metadata.modified()?)))
}

/// Check only the exact file in the launch directory. Never enumerate sessions,
/// acquire a writer lease or run recovery just to display a resume command.
pub fn resume_hint_id(
    dir: &Path,
    path: &Path,
    cancelled: &mut impl FnMut() -> bool,
) -> Option<String> {
    if cancelled() || path.parent() != Some(dir) || !is_session_jsonl(path) {
        return None;
    }
    let id = crate::session_file_id(path)?;
    if persist::open_existing_writable_regular(path).is_err()
        || crate::session_deletion_pending(path)
        || crate::rewind::rewind_txn_path(path).try_exists().ok()?
        || !matches!(
            crate::inspect_resume_log_cancellable(path, cancelled),
            crate::ScanOutcome::Completed(crate::ResumeEligibility::Resumable(_))
        )
        || cancelled()
        || !crate::rewind::points_are_readable(path)
        || cancelled()
        || !crate::lease::writer_is_idle(path)
    {
        return None;
    }
    Some(id)
}

fn is_session_jsonl(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    Uuid::parse_str(stem).is_ok()
}

fn rank_session(entry: (PathBuf, SystemTime)) -> (u128, std::ffi::OsString, PathBuf) {
    let (path, time) = entry;
    let millis = time
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    (millis, name, path)
}

#[cfg(test)]
fn select_latest(entries: impl IntoIterator<Item = (PathBuf, SystemTime)>) -> Option<PathBuf> {
    entries
        .into_iter()
        .map(rank_session)
        .max()
        .map(|(_, _, path)| path)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;

    #[test]
    fn resume_hint_id_checks_only_the_exact_file_and_never_repairs_sidecars() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (id, path) = super::create_session_file(dir).unwrap();
        let probe = || super::resume_hint_id(dir, &path, &mut || false);
        let user = serde_json::to_string(&protocol::ConversationItem::user("hello")).unwrap();
        fs::write(&path, &user).unwrap();
        let partial = dir.join(format!("{}.jsonl", &id[..8]));
        fs::write(&partial, &user).unwrap();
        assert_eq!(super::resume_hint_id(dir, &partial, &mut || false), None);
        let (_, other) = super::create_session_file(dir).unwrap();
        fs::write(&other, "corrupt").unwrap();
        assert_eq!(probe().as_deref(), Some(id.as_str()));
        assert_eq!(super::resume_hint_id(dir, &path, &mut || true), None);
        assert!(!crate::session_write_lock_path(&path).exists());

        let points = crate::rewind::rewind_points_path(&path);
        assert!(!points.exists());
        for sidecar in [
            crate::rewind::sidecar_suffix(&path, ".delete-intent"),
            crate::rewind::rewind_txn_path(&path),
            points.clone(),
        ] {
            fs::write(&sidecar, "invalid\n").unwrap();
            assert_eq!(probe(), None, "{sidecar:?}");
            assert_eq!(fs::read_to_string(&sidecar).unwrap(), "invalid\n");
            fs::remove_file(sidecar).unwrap();
        }
        fs::create_dir(&points).unwrap();
        assert_eq!(probe(), None);
        fs::remove_dir(points).unwrap();
        #[cfg(unix)]
        {
            let lease = crate::SessionWriteLease::acquire(&path).unwrap();
            assert_eq!(probe(), None);
            drop(lease);
        }
        assert_eq!(probe(), Some(id));
        assert!(crate::SessionWriteLease::acquire(&path).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn resume_hint_id_rejects_read_only_history_or_writer_anchor_without_modifying_either() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (id, path) = super::create_session_file(dir).unwrap();
        fs::write(&path, r#"{"type":"user","content":"resume"}"#).unwrap();
        let lock = crate::session_write_lock_path(&path);
        fs::write(&lock, "anchor").unwrap();
        let probe = || super::resume_hint_id(dir, &path, &mut || false);
        for file in [&path, &lock] {
            let before = fs::read(file).unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o400)).unwrap();
            assert_eq!(probe(), None, "{file:?}");
            assert_eq!(fs::read(file).unwrap(), before);
            assert_eq!(file.metadata().unwrap().permissions().mode() & 0o777, 0o400);
            fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(probe().as_deref(), Some(id.as_str()));
        }
    }

    #[cfg(unix)]
    #[test]
    fn resume_hint_id_needs_no_directory_listing() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (id, path) = super::create_session_file(dir).unwrap();
        std::fs::write(&path, r#"{"type":"user","content":"resume"}"#).unwrap();
        let original = dir.metadata().unwrap().permissions();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        let hint = super::resume_hint_id(dir, &path, &mut || false);
        std::fs::set_permissions(dir, original).unwrap();
        assert_eq!(hint, Some(id));
    }

    #[test]
    fn latest_interactive_session_path_excludes_headless_and_reports_unreadable_interactive() {
        let dir = tempfile::tempdir().unwrap();
        let base =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let (_, inter) = super::create_session_file(dir.path()).unwrap();
        let (_, head) = super::create_session_file(dir.path()).unwrap();
        let inter_lines = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&protocol::ConversationItem::system("sys")).unwrap(),
            serde_json::to_string(&protocol::ConversationItem::SessionMeta(
                protocol::SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: Some(protocol::SessionCreationSource::Interactive),
                }
            ))
            .unwrap(),
            serde_json::to_string(&protocol::ConversationItem::user("interactive")).unwrap(),
        );
        let head_lines = format!(
            "{}\n{}\n{}\n",
            serde_json::to_string(&protocol::ConversationItem::system("sys")).unwrap(),
            serde_json::to_string(&protocol::ConversationItem::SessionMeta(
                protocol::SessionMetaItem {
                    title: None,
                    manual: false,
                    creation_source: Some(protocol::SessionCreationSource::Headless),
                }
            ))
            .unwrap(),
            serde_json::to_string(&protocol::ConversationItem::user("headless")).unwrap(),
        );
        std::fs::write(&inter, inter_lines).unwrap();
        std::fs::write(&head, head_lines).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&inter)
            .unwrap()
            .set_modified(base)
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&head)
            .unwrap()
            .set_modified(base + std::time::Duration::from_secs(10))
            .unwrap();

        assert_eq!(
            super::latest_interactive_session_path(dir.path()).unwrap(),
            Some(inter)
        );
    }
    use std::time::{Duration, UNIX_EPOCH};

    use uuid::Uuid;

    use super::{
        create_session_file_with, format_time_ago, latest_session_path, list_session_paths,
        select_latest,
    };

    #[test]
    fn catalog_entry_removed_after_enumeration_is_absent_from_snapshot() {
        let home = tempfile::tempdir().unwrap();
        let (_, path) = super::create_session_file(home.path()).unwrap();
        // Hold the exact directory entry as the deterministic enumeration gate.
        let entry = std::fs::read_dir(home.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(entry.path(), path);
        std::fs::remove_file(&path).unwrap();
        assert!(super::read_session_entry(entry).unwrap().is_none());
        assert!(super::list_session_paths(home.path()).unwrap().is_empty());
    }
    #[test]
    fn format_time_ago_uses_expected_buckets() {
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        assert_eq!(
            format_time_ago(now + Duration::from_secs(5), now),
            "just now"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(59), now),
            "just now"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(60), now),
            "1m ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(59 * 60), now),
            "59m ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(60 * 60), now),
            "1h ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(23 * 3600), now),
            "23h ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(24 * 3600), now),
            "1d ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(29 * 86400), now),
            "29d ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(30 * 86400), now),
            "1mo ago"
        );
        assert_eq!(
            format_time_ago(now - Duration::from_secs(90 * 86400), now),
            "3mo ago"
        );
    }

    #[test]
    fn forced_uuid_collision_retries_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let collision = Uuid::now_v7();
        let fresh = loop {
            let id = Uuid::now_v7();
            if id != collision {
                break id;
            }
        };
        let old_path = dir.path().join(format!("{collision}.jsonl"));
        std::fs::write(&old_path, "sentinel").unwrap();
        let mut ids = VecDeque::from([collision, fresh]);

        let (created_id, created_path) =
            create_session_file_with(dir.path(), || ids.pop_front().unwrap()).unwrap();

        assert_eq!(created_id, fresh.to_string());
        assert_eq!(std::fs::read_to_string(old_path).unwrap(), "sentinel");
        assert!(created_path.exists());
    }

    #[test]
    fn latest_session_uses_mtime_then_filename_at_millisecond_precision() {
        let base = UNIX_EPOCH + Duration::from_millis(10_000);
        let older = PathBuf::from("z.jsonl");
        let newer = PathBuf::from("a.jsonl");
        assert_eq!(
            select_latest([
                (older, base),
                (newer.clone(), base + Duration::from_millis(1))
            ]),
            Some(newer),
        );

        let a = PathBuf::from("a.jsonl");
        let b = PathBuf::from("b.jsonl");
        assert_eq!(
            select_latest([(a, base), (b.clone(), base + Duration::from_nanos(900_000)),]),
            Some(b),
        );
    }

    #[test]
    fn list_session_paths_newest_first_skips_non_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let older_id = Uuid::now_v7();
        let newer_id = loop {
            let id = Uuid::now_v7();
            if id != older_id {
                break id;
            }
        };
        let older = dir.path().join(format!("{older_id}.jsonl"));
        let newer = dir.path().join(format!("{newer_id}.jsonl"));
        std::fs::write(&older, "").unwrap();
        std::fs::write(dir.path().join("skip.txt"), "").unwrap();
        std::fs::write(dir.path().join("older.jsonl"), "").unwrap();
        let listed = loop {
            std::thread::sleep(Duration::from_millis(2));
            std::fs::write(&newer, "").unwrap();
            let listed = list_session_paths(dir.path()).unwrap();
            if listed.first() == Some(&newer) {
                break listed;
            }
        };
        assert_eq!(listed, vec![newer, older]);
    }

    #[tokio::test]
    async fn session_scan_ignores_rewind_and_meta_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::now_v7();
        let session = dir.path().join(format!("{id}.jsonl"));
        std::fs::write(&session, "").unwrap();
        std::fs::write(dir.path().join(format!("{id}.jsonl.rewind_points")), "").unwrap();
        std::fs::write(dir.path().join(format!("{id}.jsonl.meta.json")), "").unwrap();
        std::fs::write(dir.path().join(format!("{id}.jsonl.tmp")), "").unwrap();
        std::fs::write(dir.path().join("older.jsonl"), "").unwrap();
        let listed = list_session_paths(dir.path()).unwrap();
        assert_eq!(listed, vec![session]);
    }

    #[tokio::test]
    async fn latest_session_path_skips_sessions_without_user_turns() {
        let dir = tempfile::tempdir().unwrap();
        let empty_id = Uuid::now_v7();
        let used_id = loop {
            let id = Uuid::now_v7();
            if id != empty_id {
                break id;
            }
        };
        let used = dir.path().join(format!("{used_id}.jsonl"));
        let empty = dir.path().join(format!("{empty_id}.jsonl"));
        let chat = crate::handle::ChatStateHandle::spawn(used.clone(), "sys".into())
            .await
            .unwrap();
        chat.push_user_message("keep me".into()).await.unwrap();
        drop(chat);
        let later = loop {
            std::thread::sleep(Duration::from_millis(2));
            std::fs::write(&empty, "{\"schema_version\":2}\n").unwrap();
            let listed = list_session_paths(dir.path()).unwrap();
            if listed.first() == Some(&empty) {
                break listed;
            }
        };
        assert_eq!(later, vec![empty, used.clone()]);
        assert_eq!(
            latest_session_path(dir.path()).unwrap().as_ref(),
            Some(&used)
        );
    }

    #[test]
    fn list_session_paths_cancellable_stops_between_entries() {
        let dir = tempfile::tempdir().unwrap();
        let (_, first) = super::create_session_file(dir.path()).unwrap();
        let (_, second) = super::create_session_file(dir.path()).unwrap();
        std::fs::write(&first, "{\"schema_version\":2}\n").unwrap();
        std::fs::write(&second, "{\"schema_version\":2}\n").unwrap();

        let checks = std::cell::Cell::new(0usize);
        let outcome = super::list_session_paths_cancellable(dir.path(), &mut || {
            let n = checks.get() + 1;
            checks.set(n);
            n >= 4
        })
        .expect("cancelled scan must not error");
        assert_eq!(outcome, crate::ScanOutcome::Cancelled);

        // NotFound stays Completed(empty), while a non-directory error after cancellation yields Cancelled.
        let missing = dir.path().join("missing_sessions_dir");
        assert_eq!(
            super::list_session_paths_cancellable(&missing, &mut || false).unwrap(),
            crate::ScanOutcome::Completed(Vec::new())
        );
        assert_eq!(
            super::list_session_paths_cancellable(&first, &mut || true).unwrap(),
            crate::ScanOutcome::Cancelled
        );
        assert!(super::list_session_paths_cancellable(&first, &mut || false).is_err());
    }
}
