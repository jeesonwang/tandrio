use std::path::{Path, PathBuf};

use protocol::ExecutionOwner;

const DROP_PREFIX: &str = "NANOBUILD_";
const DROP_EXACT: &[&str] = &["_", "SHLVL", "PPID", "PWD", "OLDPWD", "PS1", "PS2"];

pub struct ShellState {
    pub cwd: PathBuf,
    pub exports: String,
}

/// cwd and exports are readable fields. Debug redacts exports so secrets in the
/// environment do not land in logs.
#[derive(Clone, PartialEq, Eq)]
pub struct ShellStateSnapshot {
    pub cwd: PathBuf,
    pub exports: String,
}

impl std::fmt::Debug for ShellStateSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellStateSnapshot")
            .field("cwd", &self.cwd)
            .field("exports_len", &self.exports.len())
            .finish()
    }
}

/// Private shell-state dump. Only `owner` may delete it.
pub struct OwnedStateDump {
    file: Option<tempfile::NamedTempFile>,
    path: PathBuf,
    owner: ExecutionOwner,
}

impl ShellState {
    pub fn new(session_cwd: PathBuf) -> Self {
        Self {
            cwd: session_cwd,
            exports: String::new(),
        }
    }

    pub fn wrap_command(&self, command: &str, state_path: &Path) -> String {
        let cwd = shell_single_quote(&self.cwd.to_string_lossy());
        let state = shell_single_quote(&state_path.to_string_lossy());
        let mut script = format!("cd {cwd} || exit 1\n");
        if !self.exports.is_empty() {
            script.push_str(&self.exports);
            if !self.exports.ends_with('\n') {
                script.push('\n');
            }
        }
        script.push_str(command);
        script.push('\n');
        script.push_str(&format!(
            "status=$?\n{{ printf '%s\\0' \"$PWD\"; /usr/bin/env -0; }} > {state}\nexit \"$status\"\n"
        ));
        script
    }

    pub fn wrap_restore_only(&self, command: &str) -> String {
        let cwd = shell_single_quote(&self.cwd.to_string_lossy());
        let mut script = format!("cd {cwd} || exit 1\n");
        if !self.exports.is_empty() {
            script.push_str(&self.exports);
            if !self.exports.ends_with('\n') {
                script.push('\n');
            }
        }
        script.push_str(command);
        script
    }

    pub fn snapshot(&self) -> ShellStateSnapshot {
        ShellStateSnapshot {
            cwd: self.cwd.clone(),
            exports: self.exports.clone(),
        }
    }

    pub fn apply_dump(&mut self, dump: &[u8]) -> bool {
        let mut fields = dump.split(|byte| *byte == 0);
        let Some(cwd) = fields.next() else {
            return false;
        };
        let cwd = PathBuf::from(String::from_utf8_lossy(cwd).into_owned());
        if !cwd.is_absolute() || !cwd.is_dir() {
            return false;
        }
        let mut kept = String::new();
        for field in fields.filter(|field| !field.is_empty()) {
            let Some((name, value)) = split_env(field) else {
                continue;
            };
            if !valid_export_name(name)
                || DROP_EXACT.contains(&name)
                || name.starts_with(DROP_PREFIX)
            {
                continue;
            }
            kept.push_str("export ");
            kept.push_str(name);
            kept.push('=');
            kept.push_str(&shell_single_quote(&String::from_utf8_lossy(value)));
            kept.push('\n');
        }
        self.cwd = cwd;
        self.exports = kept;
        true
    }
}

pub fn append_shell_state_capture(command: &str, state_path: &Path) -> String {
    let state = shell_single_quote(&state_path.to_string_lossy());
    format!(
        "{command}\nstatus=$?\n{{ printf '%s\\0' \"$PWD\"; /usr/bin/env -0; }} > {state}\nexit \"$status\"\n"
    )
}

impl OwnedStateDump {
    pub fn create(owner: ExecutionOwner) -> std::io::Result<Self> {
        let file = private_state_file()?;
        let path = file.path().to_path_buf();
        Ok(Self {
            file: Some(file),
            path,
            owner,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn owner(&self) -> &ExecutionOwner {
        &self.owner
    }

    pub fn read_snapshot(&self) -> Option<ShellStateSnapshot> {
        let file = self.file.as_ref()?;
        let bytes = std::fs::read(file.path()).ok()?;
        let mut state = ShellState::new(PathBuf::new());
        state.apply_dump(&bytes).then(|| state.snapshot())
    }

    pub fn cleanup(&mut self, owner: &ExecutionOwner) -> std::io::Result<()> {
        if &self.owner != owner {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "shell state file owner mismatch",
            ));
        }
        if let Some(file) = self.file.as_ref() {
            remove_owned_state_file(file)?;
            // The path is already gone. Disarm NamedTempFile's Drop before
            // closing the actual file so it cannot delete a later replacement.
            let file = self.file.take().expect("checked state file");
            disarm_state_file(file);
        }
        Ok(())
    }
}

#[cfg(unix)]
fn remove_owned_state_file(file: &tempfile::NamedTempFile) -> std::io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    let owned = file.as_file().metadata()?;
    match std::fs::symlink_metadata(file.path()) {
        Ok(current) => {
            if current.dev() != owned.dev() || current.ino() != owned.ino() {
                return Err(std::io::Error::other("shell state file identity changed"));
            }
            if owned.nlink() != 1 {
                return Err(std::io::Error::other("shell state file has other links"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return if owned.nlink() == 0 {
                Ok(())
            } else {
                Err(error)
            };
        }
        Err(error) => return Err(error),
    }
    match std::fs::remove_file(file.path()) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if file.as_file().metadata()?.nlink() != 0 {
        return Err(std::io::Error::other(
            "shell state file removal is unconfirmed",
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn remove_owned_state_file(file: &tempfile::NamedTempFile) -> std::io::Result<()> {
    // An absent path alone cannot prove that the open file was not renamed.
    std::fs::remove_file(file.path())
}

fn disarm_state_file(file: tempfile::NamedTempFile) {
    let (file, mut path) = file.into_parts();
    path.disable_cleanup(true);
    drop(path);
    drop(file);
}

impl Drop for OwnedStateDump {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = remove_owned_state_file(&file);
            // An unconfirmed path must never be deleted a second time by
            // NamedTempFile's own unconditional Drop.
            disarm_state_file(file);
        }
    }
}

pub fn private_state_file() -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("shell-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    builder.tempfile()
}

#[cfg(all(test, unix))]
mod cleanup_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn cleanup_retries_the_same_file_after_permission_is_restored() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("permission regression requires an unprivileged user");
            return;
        }
        struct RestorePermissions(PathBuf, std::fs::Permissions);
        impl Drop for RestorePermissions {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, self.1.clone());
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let path = file.path().to_path_buf();
        let owner = ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let mut dump = OwnedStateDump {
            file: Some(file),
            path: path.clone(),
            owner: owner.clone(),
        };
        let original = std::fs::metadata(dir.path()).unwrap().permissions();
        let _restore = RestorePermissions(dir.path().to_path_buf(), original.clone());
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).unwrap();

        for _ in 0..2 {
            assert_eq!(
                dump.cleanup(&owner).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert!(path.exists(), "failed removal must retain the same file");
        }
        std::fs::set_permissions(dir.path(), original).unwrap();
        dump.cleanup(&owner).unwrap();
        assert!(!path.exists());
        dump.cleanup(&owner).unwrap();
    }

    #[test]
    fn cleanup_rejects_replaced_path_until_the_owned_file_is_restored() {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let path = file.path().to_path_buf();
        let moved = dir.path().join("moved-state");
        let owner = ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let mut dump = OwnedStateDump {
            file: Some(file),
            path: path.clone(),
            owner: owner.clone(),
        };
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"replacement").unwrap();

        assert!(
            dump.cleanup(&owner).is_err(),
            "a replacement is not the owned file"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert!(moved.exists());
        std::fs::remove_file(&path).unwrap();
        assert!(
            dump.cleanup(&owner).is_err(),
            "an absent old path does not retire a renamed file"
        );
        std::fs::rename(&moved, &path).unwrap();
        dump.cleanup(&owner).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn cleanup_does_not_confirm_while_another_hard_link_remains() {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let path = file.path().to_path_buf();
        let alias = dir.path().join("alias");
        let owner = ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let mut dump = OwnedStateDump {
            file: Some(file),
            path: path.clone(),
            owner: owner.clone(),
        };
        std::fs::hard_link(&path, &alias).unwrap();

        assert!(
            dump.cleanup(&owner).is_err(),
            "the owned file still has another name"
        );
        assert!(path.exists() && alias.exists());
        std::fs::remove_file(&alias).unwrap();
        dump.cleanup(&owner).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn dropping_unconfirmed_dump_does_not_delete_a_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        let path = file.path().to_path_buf();
        let moved = dir.path().join("moved-state");
        let owner = ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let mut dump = OwnedStateDump {
            file: Some(file),
            path: path.clone(),
            owner: owner.clone(),
        };
        std::fs::rename(&path, &moved).unwrap();
        std::fs::write(&path, b"replacement").unwrap();

        assert!(dump.cleanup(&owner).is_err());
        drop(dump);
        assert_eq!(std::fs::read(&path).unwrap(), b"replacement");
        assert!(
            moved.exists(),
            "the actual unconfirmed file must not be reported deleted"
        );
    }

    #[test]
    fn dropping_owned_dump_removes_the_original_file() {
        let owner = ExecutionOwner {
            session_id: "cleanup-test".into(),
            executor_id: None,
            turn_id: None,
        };
        let dump = OwnedStateDump::create(owner).unwrap();
        let path = dump.path().to_path_buf();
        assert!(path.exists());
        drop(dump);
        assert!(!path.exists());
    }
}

fn split_env(field: &[u8]) -> Option<(&str, &[u8])> {
    let equals = field.iter().position(|byte| *byte == b'=')?;
    let name = std::str::from_utf8(&field[..equals]).ok()?;
    Some((name, &field[equals + 1..]))
}

fn valid_export_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('_' | 'a'..='z' | 'A'..='Z'))
        && chars.all(|ch| matches!(ch, '_' | 'a'..='z' | 'A'..='Z' | '0'..='9'))
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
