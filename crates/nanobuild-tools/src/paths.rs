use std::path::{Path, PathBuf};

pub fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    if raw.is_empty() || raw == "." {
        return cwd.to_path_buf();
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(raw)
    }
}
