use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use protocol::ExecutionOwner;

use crate::backends::BackendShell;

pub(crate) const READONLY_STARTUP_ENV_KEYS: [&str; 2] = ["BASH_ENV", "ENV"];
pub(crate) const MAX_STATE_DUMP_BYTES: usize = 256 * 1024;
pub(crate) const MAX_SHELL_EXPORTS_BYTES: usize = 64 * 1024;

const DROP_PREFIX: &str = "TANDRIO_";
const DROP_EXACT: &[&str] = &["_", "SHLVL", "PPID", "PWD", "OLDPWD", "PS1", "PS2"];

pub(crate) fn is_internal_env_key(key: &std::ffi::OsStr) -> bool {
    key.as_encoded_bytes().starts_with(DROP_PREFIX.as_bytes())
}

pub(crate) fn read_state_dump_bounded(path: &Path) -> Option<Vec<u8>> {
    let file = crate::anchored::open_regular_path(path, true).ok()?;
    if file.metadata().ok()?.len() > MAX_STATE_DUMP_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take((MAX_STATE_DUMP_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= MAX_STATE_DUMP_BYTES).then_some(bytes)
}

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
            let quoted = shell_single_quote(&String::from_utf8_lossy(value));
            let line_len = "export ".len() + name.len() + 1 + quoted.len() + 1;
            if kept.len().saturating_add(line_len) > MAX_SHELL_EXPORTS_BYTES {
                continue;
            }
            kept.push_str("export ");
            kept.push_str(name);
            kept.push('=');
            kept.push_str(&quoted);
            kept.push('\n');
        }
        self.cwd = cwd;
        self.exports = kept;
        true
    }

    pub fn parse_exports(&self) -> Option<Vec<(String, String)>> {
        parse_shell_exports(&self.exports)
    }
}

pub(crate) fn parse_shell_exports(exports: &str) -> Option<Vec<(String, String)>> {
    if exports.is_empty() {
        return Some(Vec::new());
    }
    let mut parsed = Vec::new();
    let mut rest = exports;
    while !rest.is_empty() {
        rest = rest.strip_prefix("export ")?;
        let eq = rest.find('=')?;
        let name = &rest[..eq];
        if !valid_export_name(name) {
            return None;
        }
        rest = rest[eq + 1..].strip_prefix('\'')?;
        let mut value = String::new();
        loop {
            let quote_idx = rest.find('\'')?;
            value.push_str(&rest[..quote_idx]);
            rest = &rest[quote_idx + 1..];
            if let Some(after_escape) = rest.strip_prefix("\\''") {
                value.push('\'');
                rest = after_escape;
            } else {
                break;
            }
        }
        if !rest.is_empty() {
            rest = rest.strip_prefix('\n')?;
        }
        parsed.push((name.to_string(), value));
    }
    Some(parsed)
}

const UNCONDITIONAL_UNSAFE_ENV_KEYS: &[&str] = &[
    "GIT_EXTERNAL_DIFF",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_EXEC_PATH",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "IFS",
    "BASH_ENV",
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
];

const DELTA_UNSAFE_ENV_KEYS: &[&str] = &[
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
    "RIPGREP_CONFIG_PATH",
];

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
            .ok()
            .is_some_and(|c_path| unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 })
    }
    #[cfg(not(unix))]
    {
        true
    }
}

pub fn find_bash_in_path_dirs(path_var: &std::ffi::OsStr) -> Option<PathBuf> {
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() || !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join("bash");
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

pub fn resolve_posix_shell() -> &'static BackendShell {
    static RESOLVED_SHELL: OnceLock<BackendShell> = OnceLock::new();
    RESOLVED_SHELL.get_or_init(|| {
        let bin_bash = Path::new("/bin/bash");
        if is_executable_file(bin_bash) {
            return BackendShell::Bash {
                program: "/bin/bash".to_string(),
            };
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            if let Some(candidate) = find_bash_in_path_dirs(&path_var) {
                return BackendShell::Bash {
                    program: candidate.to_string_lossy().into_owned(),
                };
            }
        }
        BackendShell::PosixSh {
            program: "/bin/sh".to_string(),
        }
    })
}

pub fn is_unsafe_startup_env_key(key: &str) -> bool {
    UNCONDITIONAL_UNSAFE_ENV_KEYS.contains(&key) || DELTA_UNSAFE_ENV_KEYS.contains(&key)
}

pub fn has_unsafe_shell_env_override(exports: &[(String, String)], check_host_env: bool) -> bool {
    has_unsafe_shell_env_override_with(
        exports,
        check_host_env.then_some(|key: &str| std::env::var_os(key)),
    )
}

pub(crate) fn has_unsafe_shell_env_override_with(
    exports: &[(String, String)],
    inherited: Option<impl Fn(&str) -> Option<OsString>>,
) -> bool {
    if let Some(get) = &inherited {
        if UNCONDITIONAL_UNSAFE_ENV_KEYS
            .iter()
            .any(|key| get(key).is_some_and(|val| !val.is_empty()))
        {
            return true;
        }
    }

    for (key, value) in exports {
        if UNCONDITIONAL_UNSAFE_ENV_KEYS.contains(&key.as_str()) && !value.is_empty() {
            return true;
        }
        if DELTA_UNSAFE_ENV_KEYS.contains(&key.as_str()) {
            let unsafe_override = match &inherited {
                Some(get) => get(key).as_deref() != Some(std::ffi::OsStr::new(value)),
                None => !value.is_empty(),
            };
            if unsafe_override {
                return true;
            }
        }
    }

    false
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
        let bytes = read_state_dump_bounded(file.path())?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }

        fn remove(key: &'static str) -> Self {
            let previous = std::env::var_os(key);
            std::env::remove_var(key);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }

    #[test]
    fn parse_exports_roundtrips_and_flags_unsafe_overrides() {
        let _guard = ENV_LOCK.lock().unwrap();
        let dir = tempfile::tempdir().unwrap();

        let empty = ShellState::new(dir.path().to_path_buf());
        assert_eq!(empty.parse_exports(), Some(Vec::new()));

        let mut dump = Vec::new();
        dump.extend_from_slice(dir.path().to_string_lossy().as_bytes());
        dump.push(0);
        for kv in [
            "FOO=bar",
            "QUOTE_VAL=it's a 'test'",
            "MULTILINE=line1\nline2\nexport FAKE='injected'\nline3",
            "BACKSLASH=a\\'b\\",
            "UTF8=中文_替换",
            "TANDRIO_INTERNAL=dropped",
            "PWD=/dropped",
        ] {
            dump.extend_from_slice(kv.as_bytes());
            dump.push(0);
        }

        let mut state = ShellState::new(PathBuf::from("/"));
        assert!(state.apply_dump(&dump));
        assert_eq!(state.cwd, dir.path());

        let parsed = state
            .parse_exports()
            .expect("valid dump exports should parse");
        assert_eq!(
            parsed,
            vec![
                ("FOO".to_string(), "bar".to_string()),
                ("QUOTE_VAL".to_string(), "it's a 'test'".to_string()),
                (
                    "MULTILINE".to_string(),
                    "line1\nline2\nexport FAKE='injected'\nline3".to_string(),
                ),
                ("BACKSLASH".to_string(), "a\\'b\\".to_string()),
                ("UTF8".to_string(), "中文_替换".to_string()),
            ]
        );

        for malformed in [
            "FOO=bar\n",
            "export 1BAD='x'\n",
            "export FOO=unquoted\n",
            "export FOO='unterminated\n",
            "export FOO='a'b'\n",
            "export FOO='a'; touch /tmp/x\n",
            "export FOO='a'\n\n",
            "export FOO='a'export BAR='b'\n",
        ] {
            let mut bad = ShellState::new(dir.path().to_path_buf());
            bad.exports = malformed.to_string();
            assert_eq!(
                bad.parse_exports(),
                None,
                "malformed exports should fail closed: {malformed:?}"
            );
        }

        // Unconditional high-risk keys in exports
        for key in [
            "GIT_EXTERNAL_DIFF",
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
            "GIT_EXEC_PATH",
            "GIT_CONFIG",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "IFS",
            "BASH_ENV",
            "ENV",
            "SHELLOPTS",
            "BASHOPTS",
        ] {
            let _host_clear = EnvVarGuard::remove(key);
            assert!(
                has_unsafe_shell_env_override(&[(key.to_string(), "1".to_string())], true),
                "{key} in exports must be flagged"
            );
            assert!(
                has_unsafe_shell_env_override(&[(key.to_string(), "1".to_string())], false),
                "{key} in isolated exports must be flagged"
            );
        }

        // Unconditional high-risk keys in host std::env even when exports is empty (and ignored when !check_host_env)
        for (key, value) in [
            ("GIT_EXTERNAL_DIFF", "/tmp/evil-diff"),
            ("GIT_CONFIG", "/tmp/evil-gitconfig"),
            ("LD_PRELOAD", "/tmp/evil.so"),
            ("BASH_ENV", "/tmp/evil-bashenv"),
            ("ENV", "/tmp/evil-env"),
            ("SHELLOPTS", "errexit"),
            ("BASHOPTS", "extglob"),
        ] {
            let _host_set = EnvVarGuard::set(key, value);
            assert!(
                has_unsafe_shell_env_override(&[], true),
                "host {key} must flag check_host_env=true"
            );
            assert!(
                !has_unsafe_shell_env_override(&[], false),
                "host {key} must not flag clean isolated backend"
            );
        }

        // Delta-aware config override keys
        {
            let _host_clear = EnvVarGuard::remove("GIT_CONFIG_GLOBAL");
            assert!(has_unsafe_shell_env_override(
                &[(
                    "GIT_CONFIG_GLOBAL".to_string(),
                    "/tmp/evil-gitconfig".to_string(),
                )],
                true
            ));
        }
        {
            let _host_set = EnvVarGuard::set("GIT_CONFIG_GLOBAL", "/etc/gitconfig");
            assert!(
                !has_unsafe_shell_env_override(
                    &[(
                        "GIT_CONFIG_GLOBAL".to_string(),
                        "/etc/gitconfig".to_string()
                    )],
                    true
                ),
                "unchanged GIT_CONFIG_GLOBAL must be allowed when inheriting host process"
            );
            assert!(
                has_unsafe_shell_env_override(
                    &[(
                        "GIT_CONFIG_GLOBAL".to_string(),
                        "/etc/gitconfig".to_string()
                    )],
                    false
                ),
                "GIT_CONFIG_GLOBAL in isolated exports must be flagged regardless of host value"
            );
        }
        {
            let _host_set = EnvVarGuard::set("RIPGREP_CONFIG_PATH", "/etc/ripgreprc");
            assert!(
                !has_unsafe_shell_env_override(
                    &[(
                        "RIPGREP_CONFIG_PATH".to_string(),
                        "/etc/ripgreprc".to_string(),
                    )],
                    true
                ),
                "unchanged RIPGREP_CONFIG_PATH must be allowed"
            );
            assert!(
                has_unsafe_shell_env_override(
                    &[(
                        "RIPGREP_CONFIG_PATH".to_string(),
                        "/tmp/override-ripgreprc".to_string(),
                    )],
                    true
                ),
                "changed RIPGREP_CONFIG_PATH must be flagged"
            );
        }

        // Safe environment keys must be allowed
        {
            let _clear_git_ext = EnvVarGuard::remove("GIT_EXTERNAL_DIFF");
            let _clear_git_dir = EnvVarGuard::remove("GIT_DIR");
            let _clear_git_work_tree = EnvVarGuard::remove("GIT_WORK_TREE");
            let _clear_git_common = EnvVarGuard::remove("GIT_COMMON_DIR");
            let _clear_git_index = EnvVarGuard::remove("GIT_INDEX_FILE");
            let _clear_git_exec = EnvVarGuard::remove("GIT_EXEC_PATH");
            let _clear_git_cfg = EnvVarGuard::remove("GIT_CONFIG");
            let _clear_git_cfg_params = EnvVarGuard::remove("GIT_CONFIG_PARAMETERS");
            let _clear_git_cfg_cnt = EnvVarGuard::remove("GIT_CONFIG_COUNT");
            let _clear_ld = EnvVarGuard::remove("LD_PRELOAD");
            let _clear_dyld = EnvVarGuard::remove("DYLD_INSERT_LIBRARIES");
            let _clear_ifs = EnvVarGuard::remove("IFS");
            let _clear_bash_env = EnvVarGuard::remove("BASH_ENV");
            let _clear_env = EnvVarGuard::remove("ENV");
            let _clear_shellopts = EnvVarGuard::remove("SHELLOPTS");
            let _clear_bashopts = EnvVarGuard::remove("BASHOPTS");
            assert!(!has_unsafe_shell_env_override(
                &[
                    ("GIT_ASKPASS".to_string(), "echo".to_string()),
                    (
                        "GIT_SSH_COMMAND".to_string(),
                        "ssh -F /dev/null".to_string()
                    ),
                    ("PATH".to_string(), "/usr/bin:/bin".to_string()),
                    ("HOME".to_string(), "/home/user".to_string()),
                    ("PAGER".to_string(), "cat".to_string()),
                ],
                true
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn find_bash_in_path_dirs_skips_empty_and_relative_entries() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let rel_base = dir.path().join("rel");
        let abs_dir = dir.path().join("abs");
        std::fs::create_dir_all(&rel_base).unwrap();
        std::fs::create_dir_all(&abs_dir).unwrap();
        let abs_bash = abs_dir.join("bash");
        std::fs::write(&abs_bash, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&abs_bash, std::fs::Permissions::from_mode(0o755)).unwrap();

        let rel_only = std::ffi::OsStr::new(":relative_bin:./local_bin");
        assert_eq!(find_bash_in_path_dirs(rel_only), None);

        let joined = std::env::join_paths([
            std::ffi::OsString::from(""),
            std::ffi::OsString::from("relative_bin"),
            abs_dir.into_os_string(),
        ])
        .unwrap();
        assert_eq!(find_bash_in_path_dirs(&joined), Some(abs_bash.clone()));

        let non_exec = dir.path().join("plain.sh");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&non_exec));
        assert!(is_executable_file(&abs_bash));
    }

    #[test]
    fn apply_dump_caps_exports_at_limit_preserving_parse_validity() {
        let dir = tempfile::tempdir().unwrap();
        let big_val = "x".repeat(MAX_SHELL_EXPORTS_BYTES);
        let mut dump = format!("{}\0SMALL=ok\0BIG={big_val}\0", dir.path().display());
        for i in 0..40 {
            dump.push_str(&format!("K{i}={}\0", "y".repeat(2048)));
        }
        let mut state = ShellState::new(dir.path().to_path_buf());
        assert!(state.apply_dump(dump.as_bytes()));
        assert!(state.exports.len() <= MAX_SHELL_EXPORTS_BYTES);
        assert!(state.exports.contains("SMALL='ok'"));
        assert!(!state.exports.contains("BIG="));
        assert!(state.parse_exports().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn read_state_dump_bounded_rejects_symlink_and_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.dump");
        let link = dir.path().join("link.dump");
        std::fs::write(&target, b"ok").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(read_state_dump_bounded(&link).is_none());

        let big = dir.path().join("big.dump");
        std::fs::write(&big, vec![b'a'; MAX_STATE_DUMP_BYTES + 1]).unwrap();
        assert!(read_state_dump_bounded(&big).is_none());
    }
}
