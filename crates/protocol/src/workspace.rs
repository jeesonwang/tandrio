use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Who is executing a command, budget check, or file operation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionOwner {
    pub session_id: String,
    pub executor_id: Option<String>,
    pub turn_id: Option<String>,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    #[error("workspace root is not absolute: {path}")]
    NotAbsolute { path: String },
}

/// Declared workspace roots. Paths are normalized lexically and de-duplicated
/// without consulting this machine's filesystem, so a remote root is not proved
/// by canonicalizing the same string locally.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceIdentity {
    namespace: String,
    roots: Vec<PathBuf>,
}

impl WorkspaceIdentity {
    pub fn new(
        namespace: String,
        cwd: PathBuf,
        additional: Vec<PathBuf>,
    ) -> Result<Self, WorkspaceError> {
        let mut declared = Vec::with_capacity(1 + additional.len());
        declared.push(cwd);
        declared.extend(additional);
        let mut roots = Vec::with_capacity(declared.len());
        for root in declared {
            if !root.is_absolute() {
                return Err(WorkspaceError::NotAbsolute {
                    path: root.display().to_string(),
                });
            }
            let normalized = normalize_lexically(&root);
            if !normalized.is_absolute() {
                return Err(WorkspaceError::NotAbsolute {
                    path: normalized.display().to_string(),
                });
            }
            if roots.iter().any(|existing| existing == &normalized) {
                continue;
            }
            roots.push(normalized);
        }
        Ok(Self { namespace, roots })
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

/// Collapse `.` and `..` without `canonicalize`.
pub fn normalize_lexically(path: &Path) -> PathBuf {
    let mut stack: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match stack.last() {
                Some(Component::Normal(_)) => {
                    stack.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => stack.push(component),
            },
            other => stack.push(other),
        }
    }
    stack
        .iter()
        .map(|component| component.as_os_str())
        .collect()
}
