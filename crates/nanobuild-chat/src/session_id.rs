use std::fs::OpenOptions;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use uuid::Uuid;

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
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok((id, path)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

pub fn latest_session_path(dir: &Path) -> io::Result<Option<PathBuf>> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    for ent in read_dir {
        let ent = ent?;
        let path = ent.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let modified = ent.metadata()?.modified()?;
        entries.push((path, modified));
    }
    Ok(select_latest(entries))
}

fn select_latest(entries: impl IntoIterator<Item = (PathBuf, SystemTime)>) -> Option<PathBuf> {
    entries
        .into_iter()
        .map(|(path, time)| {
            let millis = time
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let name = path
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_default();
            (millis, name, path)
        })
        .max()
        .map(|(_, _, path)| path)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    use uuid::Uuid;

    use super::{create_session_file_with, select_latest};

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
}
