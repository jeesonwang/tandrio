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
            "status=$?\n{{ pwd; export -p; }} > {state}\nexit \"$status\"\n"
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

    pub fn apply_dump(&mut self, dump: &str) -> bool {
        let mut lines = dump.lines();
        let Some(cwd) = lines.next() else {
            return false;
        };
        let cwd = PathBuf::from(cwd);
        if !cwd.is_absolute() || !cwd.is_dir() {
            return false;
        }
        let mut kept = String::new();
        for line in lines {
            if let Some(name) = export_name(line) {
                if DROP_EXACT.contains(&name) || name.starts_with(DROP_PREFIX) {
                    continue;
                }
            }
            kept.push_str(line);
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

fn export_name(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("export ")?;
    rest.split('=').next()
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}
