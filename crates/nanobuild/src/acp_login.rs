//! Masked terminal login. The public flag and the private worker share this path.
use crate::Cli;
use std::ffi::OsString;
use std::fs::OpenOptions;
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

pub const TERMINAL_LOGIN_ARG: &str = "--_acp-terminal-login-worker";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginRequest {
    pub provider: String,
    pub config: PathBuf,
}

pub fn run_public_login(cli: &Cli) -> i32 {
    let Some(provider) = cli.provider.as_deref() else {
        eprintln!("--acp-login requires --provider");
        return 2;
    };
    let Some(config) = cli.config.clone() else {
        eprintln!("--acp-login requires --config");
        return 2;
    };
    if provider.trim().is_empty() || provider != provider.trim() {
        eprintln!("invalid provider");
        return 2;
    }
    run_masked_login(&LoginRequest {
        provider: provider.to_string(),
        config,
    })
}

pub fn normalize_terminal_args(args: &[OsString]) -> Result<LoginRequest, String> {
    let mut config = None;
    let mut provider = None;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].to_string_lossy();
        if arg == "--pattern-worker"
            || arg == "--acp-login"
            || arg == "-p"
            || arg == "--print"
            || arg == "--resume"
            || arg.starts_with("--resume=")
        {
            return Err("terminal login rejected a conflicting argument".into());
        }
        if arg == "--acp" || arg == TERMINAL_LOGIN_ARG {
            index += 1;
            continue;
        }
        let (name, inline) = if let Some((name, value)) = arg.split_once('=') {
            (name.to_string(), Some(value.to_string()))
        } else {
            (arg.to_string(), None)
        };
        let value = match inline {
            Some(value) => value,
            None => {
                index += 1;
                args.get(index)
                    .ok_or_else(|| "terminal login is missing a value".to_string())?
                    .to_string_lossy()
                    .into_owned()
            }
        };
        match name.as_str() {
            "--config" => assign(&mut config, value)?,
            "--provider" => assign(&mut provider, value)?,
            "--api" | "--base-url" | "--model" => {}
            _ => return Err("terminal login rejected an unknown argument".into()),
        }
        index += 1;
    }
    let provider = provider.ok_or_else(|| "terminal login requires one provider".to_string())?;
    let config = config.ok_or_else(|| "terminal login requires --config".to_string())?;
    if provider.trim().is_empty() || provider != provider.trim() {
        return Err("invalid provider".into());
    }
    Ok(LoginRequest {
        provider,
        config: PathBuf::from(config),
    })
}

fn assign(slot: &mut Option<String>, value: String) -> Result<(), String> {
    match slot {
        Some(existing) if existing == &value => Ok(()),
        Some(_) => Err("terminal login rejected a conflicting argument".into()),
        None => {
            *slot = Some(value);
            Ok(())
        }
    }
}

pub fn run_masked_login(request: &LoginRequest) -> i32 {
    let tty = match OpenOptions::new().read(true).write(true).open("/dev/tty") {
        Ok(tty) => tty,
        Err(_) => {
            eprintln!("terminal login requires a TTY");
            return 2;
        }
    };
    match read_and_maybe_save(request, tty) {
        Ok(true) => 0,
        Ok(false) => 2,
        Err(error) => {
            eprintln!("{error}");
            2
        }
    }
}

fn read_and_maybe_save(request: &LoginRequest, mut tty: std::fs::File) -> Result<bool, String> {
    let _echo = EchoGuard::disable(tty.try_clone().map_err(|err| err.to_string())?)?;
    write!(tty, "API key for {}: ", request.provider).map_err(|err| err.to_string())?;
    tty.flush().map_err(|err| err.to_string())?;
    let key = read_secret(&mut tty)?;
    writeln!(tty).map_err(|err| err.to_string())?;
    drop(_echo);
    if key.is_empty() {
        return Ok(false);
    }
    writeln!(
        tty,
        "Save the key for provider {} to {}? Type save to confirm.",
        request.provider,
        request.config.display()
    )
    .map_err(|err| err.to_string())?;
    let mut confirm = String::new();
    io::BufReader::new(tty)
        .read_line(&mut confirm)
        .map_err(|err| err.to_string())?;
    if confirm.trim() != "save" {
        return Ok(false);
    }
    save_provider_key(&request.config, &request.provider, &key)
}

pub fn save_provider_key(path: &Path, provider: &str, key: &str) -> Result<bool, String> {
    if key.is_empty() || key.chars().any(char::is_control) {
        return Err("refusing to save an empty credential".into());
    }
    let original = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(_) => return Err("credential file is unavailable".into()),
    };
    let mut document = original
        .parse::<toml_edit::DocumentMut>()
        .map_err(|_| "credential file is unavailable".to_string())?;
    if provider == "default" {
        document["api_key"] = toml_edit::value(key);
    } else {
        set_named_key(&mut document, provider, key)?;
    }
    write_private(path, &document.to_string())?;
    Ok(true)
}

fn set_named_key(
    document: &mut toml_edit::DocumentMut,
    provider: &str,
    key: &str,
) -> Result<(), String> {
    let providers = document
        .entry("providers")
        .or_insert(toml_edit::Item::ArrayOfTables(
            toml_edit::ArrayOfTables::new(),
        ));
    let tables = providers
        .as_array_of_tables_mut()
        .ok_or_else(|| "credential file is unavailable".to_string())?;
    for table in tables.iter_mut() {
        if table.get("id").and_then(|value| value.as_str()) == Some(provider) {
            table.insert("api_key", toml_edit::value(key));
            return Ok(());
        }
    }
    let mut table = toml_edit::Table::new();
    table.insert("id", toml_edit::value(provider));
    table.insert("api_key", toml_edit::value(key));
    tables.push(table);
    Ok(())
}

fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|_| "credential file is unavailable".to_string())?;
    }
    let tmp = path.with_extension(format!("toml.{}.tmp", uuid::Uuid::now_v7().simple()));
    let file = {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options
            .open(&tmp)
            .map_err(|_| "credential file is unavailable".to_string())?
    };
    let mut file = file;
    file.write_all(contents.as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| "credential file is unavailable".to_string())?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(|_| {
        let _ = std::fs::remove_file(&tmp);
        "credential file is unavailable".to_string()
    })?;
    if let Some(parent) = path.parent() {
        if parent.as_os_str().is_empty() {
            return Ok(());
        }
        let dir = std::fs::File::open(parent)
            .map_err(|_| "credential file is unavailable".to_string())?;
        dir.sync_all()
            .map_err(|_| "credential file is unavailable".to_string())?;
    }
    Ok(())
}

fn read_secret(input: &mut impl Read) -> Result<String, String> {
    let mut bytes = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let read = input.read(&mut byte).map_err(|err| err.to_string())?;
        if read == 0 {
            break;
        }
        match byte[0] {
            b'\n' | b'\r' => break,
            0x7f | 0x08 => pop_scalar(&mut bytes),
            0x03 | 0x04 => return Ok(String::new()),
            value => bytes.push(value),
        }
    }
    String::from_utf8(bytes).map_err(|_| "refusing a non-text credential".to_string())
}

fn pop_scalar(bytes: &mut Vec<u8>) {
    if bytes.pop().is_none() {
        return;
    }
    while bytes
        .last()
        .is_some_and(|byte| byte & 0b1100_0000 == 0b1000_0000)
    {
        bytes.pop();
    }
}

struct EchoGuard {
    fd: i32,
    original: libc::termios,
}

impl EchoGuard {
    fn disable(file: std::fs::File) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = file.as_raw_fd();
            let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
            if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
                return Err("terminal login requires a TTY".into());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON);
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
                return Err("terminal login requires a TTY".into());
            }
            std::mem::forget(file);
            unsafe {
                std::ptr::addr_of_mut!(RESTORE_TERM).write(original);
                RESTORE_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
                libc::signal(libc::SIGINT, restore_echo_and_exit as usize);
            }
            return Ok(Self { fd, original });
        }
        #[cfg(not(unix))]
        {
            let _ = file;
            Err("terminal login requires a TTY".into())
        }
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            RESTORE_FD.store(-1, std::sync::atomic::Ordering::SeqCst);
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::tcsetattr(self.fd, libc::TCSANOW, &self.original);
            libc::close(self.fd);
        }
    }
}

#[cfg(unix)]
static RESTORE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static mut RESTORE_TERM: libc::termios = unsafe { std::mem::zeroed() };

#[cfg(unix)]
extern "C" fn restore_echo_and_exit(_: libc::c_int) {
    let fd = RESTORE_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, std::ptr::addr_of!(RESTORE_TERM));
        }
    }
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_DFL);
        libc::raise(libc::SIGINT);
    }
}
