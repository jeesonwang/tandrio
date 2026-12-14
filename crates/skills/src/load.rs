use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::catalog::SkillCatalog;
use crate::parse::{hash_bytes, skill_markdown_body};
use crate::template::expand_template;
use crate::types::{
    InvocationSource, LoadedSkill, SkillError, SkillInfo, MAX_SKILL_ARGS_BYTES,
    MAX_SKILL_FILE_BYTES,
};

#[derive(Debug, Clone)]
pub struct PreparedSkillCall {
    pub catalog: Arc<SkillCatalog>,
    pub name: String,
    pub path: PathBuf,
    pub model_source: String,
    pub model_base_directory: String,
    pub model_path: String,
    pub expected_hash: String,
    pub args: String,
    pub source: InvocationSource,
}

pub fn prepare_skill_call(
    catalog: Arc<SkillCatalog>,
    name: &str,
    args: &str,
    source: InvocationSource,
) -> Result<PreparedSkillCall, SkillError> {
    if args.len() > MAX_SKILL_ARGS_BYTES {
        return Err(SkillError::Limit(format!(
            "skill args exceed {MAX_SKILL_ARGS_BYTES} bytes"
        )));
    }
    let info = catalog.resolve(name)?;
    ensure_eligible(info, source)?;
    let model_source = if info.model_source.is_empty() {
        info.source.clone()
    } else {
        info.model_source.clone()
    };
    let model_base_directory = if info.model_base_directory.is_empty() {
        info.base_directory.display().to_string()
    } else {
        info.model_base_directory.clone()
    };
    let model_path = format!("{model_base_directory}/SKILL.md");
    Ok(PreparedSkillCall {
        name: info.name.clone(),
        path: info.path.clone(),
        model_source,
        model_base_directory,
        model_path,
        expected_hash: info.hash.clone(),
        args: args.to_string(),
        source,
        catalog,
    })
}

pub fn load_skill(
    catalog: &SkillCatalog,
    name: &str,
    args: &str,
    source: InvocationSource,
) -> Result<LoadedSkill, SkillError> {
    load_prepared(&prepare_skill_call(
        Arc::new(catalog.clone()),
        name,
        args,
        source,
    )?)
}

pub async fn load_prepared_from(
    prepared: &PreparedSkillCall,
    source: &dyn crate::DiscoverySource,
) -> Result<LoadedSkill, SkillError> {
    let bytes = source.read(prepared.path.clone()).await.map_err(|error| {
        if error.is_cancelled() {
            SkillError::Cancelled
        } else {
            SkillError::Io(error.message)
        }
    })?;
    if bytes.len() > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "file {} exceeds {MAX_SKILL_FILE_BYTES} bytes",
            prepared.model_path
        )));
    }
    finish_load(prepared, &bytes)
}

pub fn load_prepared(prepared: &PreparedSkillCall) -> Result<LoadedSkill, SkillError> {
    let bytes = read_skill_bytes(&prepared.path, &prepared.model_path)?;
    finish_load(prepared, &bytes)
}

fn finish_load(prepared: &PreparedSkillCall, bytes: &[u8]) -> Result<LoadedSkill, SkillError> {
    let actual_hash = hash_bytes(bytes);
    if actual_hash != prepared.expected_hash {
        return Err(SkillError::Changed(prepared.name.clone()));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| SkillError::InvalidMetadata("SKILL.md is not valid UTF-8".into()))?;
    let body = skill_markdown_body(text)?;
    let info = prepared.catalog.get(&prepared.name);
    let source = info
        .map(|info| info.source.clone())
        .unwrap_or_else(|| prepared.path.display().to_string());
    let model_source = info
        .filter(|info| !info.model_source.is_empty())
        .map(|info| info.model_source.clone())
        .unwrap_or_else(|| prepared.model_source.clone());
    let base_directory = info
        .map(|info| info.base_directory.clone())
        .unwrap_or_else(|| {
            prepared
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| prepared.path.clone())
        });
    let model_base_directory = info
        .filter(|info| !info.model_base_directory.is_empty())
        .map(|info| info.model_base_directory.clone())
        .unwrap_or_else(|| prepared.model_base_directory.clone());
    let content = expand_template(&body, &prepared.args, Path::new(&model_base_directory))?;
    Ok(LoadedSkill {
        name: prepared.name.clone(),
        source,
        model_source,
        base_directory,
        model_base_directory,
        content,
        raw_markdown: text.to_string(),
    })
}

fn ensure_eligible(info: &SkillInfo, source: InvocationSource) -> Result<(), SkillError> {
    let allowed = match source {
        InvocationSource::User => info.user_invocable,
        InvocationSource::Model => !info.disable_model_invocation,
    };
    if allowed {
        Ok(())
    } else {
        Err(SkillError::InvocationDenied(info.name.clone()))
    }
}

fn read_skill_bytes(path: &Path, model_path: &str) -> Result<Vec<u8>, SkillError> {
    let file = open_skill_file(path, model_path)?;
    let mut buf = Vec::new();
    file.take(MAX_SKILL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_error(model_path, err))?;
    if buf.len() > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "file {model_path} exceeds {MAX_SKILL_FILE_BYTES} bytes"
        )));
    }
    Ok(buf)
}

fn open_skill_file(path: &Path, model_path: &str) -> Result<File, SkillError> {
    let file = open_path_nofollow(path).map_err(|err| map_open_err(model_path, err))?;
    let meta = file.metadata().map_err(|err| io_error(model_path, err))?;
    if !meta.is_file() {
        return Err(SkillError::Io(format!(
            "{model_path} is not a regular file"
        )));
    }
    Ok(file)
}

fn io_error(model_path: &str, err: io::Error) -> SkillError {
    SkillError::Io(format!("{model_path}: {err}"))
}

fn map_open_err(model_path: &str, err: io::Error) -> SkillError {
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(libc::ELOOP) {
            return SkillError::OutsideRoot(model_path.to_string());
        }
    }
    io_error(model_path, err)
}

pub(crate) fn open_under_root_nofollow(root: &Path, path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        open_under_root_nofollow_unix(root, path)
    }
    #[cfg(not(unix))]
    {
        let _ = root;
        File::open(path)
    }
}

fn open_path_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        open_under_root_nofollow_unix(Path::new("/"), path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

#[cfg(unix)]
fn open_under_root_nofollow_unix(root: &Path, path: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Component;

    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "skill path must be absolute",
        ));
    }
    let rel = path.strip_prefix(root).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "skill path is outside trust root",
        )
    })?;

    let mut components: Vec<_> = rel.components().collect();
    let leaf = match components.pop() {
        Some(Component::Normal(name)) => CString::new(name.as_bytes()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
        })?,
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "skill path has no leaf component",
            ));
        }
    };

    let mut current = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(root)?;
    for component in components {
        match component {
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "skill path contains ..",
                ));
            }
            Component::Normal(name) => {
                let cname = CString::new(name.as_bytes()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "path component contains NUL")
                })?;
                let fd = unsafe {
                    libc::openat(
                        current.as_raw_fd(),
                        cname.as_ptr(),
                        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                current = File::from(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }

    let fd = unsafe {
        libc::openat(
            current.as_raw_fd(),
            leaf.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}
