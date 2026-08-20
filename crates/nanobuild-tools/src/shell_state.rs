use std::path::{Path, PathBuf};

const DROP_PREFIX: &str = "NANOBUILD_";
const DROP_EXACT: &[&str] = &["_", "SHLVL", "PPID", "PWD", "OLDPWD", "PS1", "PS2"];

pub struct ShellState {
    pub cwd: PathBuf,
    pub exports: String,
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

pub fn private_state_file() -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("nanobuild-shell-");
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
