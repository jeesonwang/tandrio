use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::persist;

pub fn cwd_hash(cwd: &Path) -> io::Result<String> {
    let canonical = cwd.canonicalize()?;
    let utf8 = canonical
        .to_str()
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidData, "cwd is not valid UTF-8"))?;
    let digest = Sha256::digest(utf8.as_bytes());
    Ok(digest.iter().take(8).map(|b| format!("{b:02x}")).collect())
}

pub fn sessions_dir(home: &Path, cwd: &Path) -> io::Result<PathBuf> {
    Ok(home
        .join(".nanobuild")
        .join("sessions")
        .join(cwd_hash(cwd)?))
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
    Ok(list_session_paths(dir)?.into_iter().next())
}

/// Newest first. Same ranking as `latest_session_path`: mtime (ms), then filename.
pub fn list_session_paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut ranked = scan_session_entries(dir)?
        .into_iter()
        .map(rank_session)
        .collect::<Vec<_>>();
    ranked.sort();
    ranked.reverse();
    Ok(ranked.into_iter().map(|(_, _, path)| path).collect())
}

fn scan_session_entries(dir: &Path) -> io::Result<Vec<(PathBuf, SystemTime)>> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    for ent in read_dir {
        let ent = ent?;
        let path = ent.path();
        if !is_session_jsonl(&path) {
            continue;
        }
        let modified = ent.metadata()?.modified()?;
        entries.push((path, modified));
    }
    Ok(entries)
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
    use std::time::{Duration, UNIX_EPOCH};

    use uuid::Uuid;

    use super::{create_session_file_with, list_session_paths, select_latest};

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
}
