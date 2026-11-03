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
    Ok(PreparedSkillCall {
        name: info.name.clone(),
        path: info.path.clone(),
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
            prepared.path.display()
        )));
    }
    finish_load(prepared, &bytes)
}

pub fn load_prepared(prepared: &PreparedSkillCall) -> Result<LoadedSkill, SkillError> {
    let bytes = read_skill_bytes(&prepared.path)?;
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
    let base_directory = info
        .map(|info| info.base_directory.clone())
        .unwrap_or_else(|| {
            prepared
                .path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| prepared.path.clone())
        });
    let content = expand_template(&body, &prepared.args, &base_directory)?;
    Ok(LoadedSkill {
        name: prepared.name.clone(),
        source,
        base_directory,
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

fn read_skill_bytes(path: &Path) -> Result<Vec<u8>, SkillError> {
    let file = open_skill_file(path)?;
    let mut buf = Vec::new();
    file.take(MAX_SKILL_FILE_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|err| io_error(path, err))?;
    if buf.len() > MAX_SKILL_FILE_BYTES {
        return Err(SkillError::Limit(format!(
            "file {} exceeds {MAX_SKILL_FILE_BYTES} bytes",
            path.display()
        )));
    }
    Ok(buf)
}

fn open_skill_file(path: &Path) -> Result<File, SkillError> {
    let file = open_path_nofollow(path).map_err(|err| map_open_err(path, err))?;
    let meta = file.metadata().map_err(|err| io_error(path, err))?;
    if !meta.is_file() {
        return Err(SkillError::Io(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn io_error(path: &Path, err: io::Error) -> SkillError {
    SkillError::Io(format!("{}: {err}", path.display()))
}

fn map_open_err(path: &Path, err: io::Error) -> SkillError {
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(libc::ELOOP) {
            return SkillError::OutsideRoot(path.display().to_string());
        }
    }
    io_error(path, err)
}

fn open_path_nofollow(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        open_path_nofollow_unix(path)
    }
    #[cfg(not(unix))]
    {
        File::open(path)
    }
}

#[cfg(unix)]
fn open_path_nofollow_unix(path: &Path) -> io::Result<File> {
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

    let mut components: Vec<_> = path.components().collect();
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
        .open("/")?;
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
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(File::from(unsafe { OwnedFd::from_raw_fd(fd) }))
}
