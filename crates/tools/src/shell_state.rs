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
        if let Some(file) = self.file.take() {
            file.close()?;
        }
        Ok(())
    }
}

impl Drop for OwnedStateDump {
    fn drop(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.close();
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
