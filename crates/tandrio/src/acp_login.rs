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
        eprintln!("--acp-login requires --provider. Pass --provider with the provider id from config.toml.");
        return 2;
    };
    let Some(config) = cli.config.clone() else {
        eprintln!("--acp-login requires --config. Pass --config with the path to config.toml.");
        return 2;
    };
    if provider.trim().is_empty() || provider != provider.trim() {
        eprintln!("invalid provider. Pass a non-empty provider id without surrounding spaces.");
        return 2;
    }
    run_masked_login(&LoginRequest {
        provider: provider.to_string(),
        config,
    })
}

pub fn normalize_terminal_args(args: &[OsString]) -> Result<LoginRequest, String> {
    parse_terminal_args(args).map(|(request, _)| request)
}

fn parse_terminal_args(args: &[OsString]) -> Result<(LoginRequest, Option<String>), String> {
    use clap::Parser;
    let rejected = || "terminal login rejected a conflicting or unknown argument".to_string();
    let mut values = std::collections::BTreeMap::<String, OsString>::new();
    let mut flags = std::collections::BTreeSet::<String>::new();
    let mut worker = 0;
    let mut handoff: Option<String> = None;
    let mut index = 1;
    while index < args.len() {
        let arg = args[index].to_str().ok_or_else(rejected)?;
        if arg == TERMINAL_LOGIN_ARG {
            worker += 1;
            index += 1;
            continue;
        }
        let (name, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        let name = match name {
            "--yolo" | "--always-approve" => "--bypass",
            other => other,
        };
        if name == "--_acp-terminal-handoff" {
            let token = match inline {
                Some(value) => value.to_string(),
                None => {
                    index += 1;
                    args.get(index)
                        .and_then(|value| value.to_str())
                        .ok_or_else(rejected)?
                        .to_string()
                }
            };
            if handoff.as_ref().is_some_and(|existing| existing != &token) {
                return Err(rejected());
            }
            handoff = Some(token);
            index += 1;
            continue;
        }
        if matches!(name, "--acp" | "--auto" | "--bypass" | "--accept-edits") {
            if inline.is_some() {
                return Err(rejected());
            }
            flags.insert(name.into());
            index += 1;
            continue;
        }
        if !matches!(
            name,
            "--config"
                | "--provider"
                | "--acp-state-dir"
                | "--log-file"
                | "--api"
                | "--base-url"
                | "--model"
                | "--context-window"
                | "--max-completion-tokens"
                | "--auto-compact-threshold"
                | "--max-turns"
        ) {
            return Err(rejected());
        }
        let value = match inline {
            Some(value) => OsString::from(value),
            None => {
                index += 1;
                args.get(index).cloned().ok_or_else(rejected)?
            }
        };
        if let Some(existing) = values.get(name) {
            if existing != &value {
                return Err(rejected());
            }
        } else {
            values.insert(name.into(), value);
        }
        index += 1;
    }
    if worker != 1 {
        return Err(rejected());
    }
    let mut normalized = vec![OsString::from("tandrio")];
    normalized.extend(flags.into_iter().map(OsString::from));
    for (key, value) in values {
        normalized.push(key.into());
        normalized.push(value);
    }
    // Use the real CLI validators for numeric ranges and option arity. Never
    // print clap diagnostics here: they may include credential-bearing argv.
    let cli = Cli::try_parse_from(normalized).map_err(|_| rejected())?;
    if crate::cli::acp_conflict(&cli).is_some() {
        return Err(rejected());
    }
    let provider = cli.provider.ok_or_else(rejected)?;
    if provider.trim().is_empty()
        || provider != provider.trim()
        || provider.chars().any(char::is_control)
    {
        return Err(rejected());
    }
    let config = if cli.acp {
        let state = cli
            .acp_state_dir
            .or_else(dirs::home_dir)
            .ok_or_else(rejected)?;
        if !state.is_absolute() {
            return Err(rejected());
        }
        let actual = crate::config::config_path(&state);
        if cli.config.as_ref().is_some_and(|path| path != &actual) {
            return Err(rejected());
        }
        actual
    } else {
        cli.config.ok_or_else(rejected)?
    };
    Ok((LoginRequest { provider, config }, handoff))
}

pub fn run_terminal_login(args: &[OsString]) -> i32 {
    match parse_terminal_args(args) {
        Ok((request, handoff)) => run_masked_login_with_handoff(&request, handoff.as_deref()),
        Err(error) => {
            eprintln!("{error}. Restart login from the ACP client.");
            2
        }
    }
}

pub fn run_masked_login(request: &LoginRequest) -> i32 {
    run_masked_login_with_handoff(request, None)
}

fn run_masked_login_with_handoff(request: &LoginRequest, handoff: Option<&str>) -> i32 {
    #[cfg(unix)]
    if let Some(token) = handoff {
        if crate::acp_terminal_handoff::validate_pending(&request.config, &request.provider, token)
            .is_err()
        {
            eprintln!("terminal login handoff is unavailable. Restart login from the ACP client.");
            return 2;
        }
    }
    let tty = match OpenOptions::new().read(true).write(true).open("/dev/tty") {
        Ok(tty) => tty,
        Err(_) => {
            eprintln!("terminal login requires a TTY. Run --acp-login in an interactive terminal.");
            return 2;
        }
    };
    match read_and_maybe_save(request, &tty, handoff) {
        Ok(true) => 0,
        Ok(false) => 2,
        Err(error) => {
            eprintln!("{error}. Check the provider id and read/write permissions on the file passed to --config.");
            2
        }
    }
}

fn read_and_maybe_save(
    request: &LoginRequest,
    mut tty: &std::fs::File,
    handoff: Option<&str>,
) -> Result<bool, String> {
    // Echo restoration and signal dispositions are process-wide. A second
    // prompt must not replace them while the first login is reading.
    static LOGIN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _login = LOGIN.lock().unwrap_or_else(|err| err.into_inner());
    let echo = EchoGuard::disable(tty)?;
    write!(tty, "API key for {}: ", request.provider).map_err(|err| err.to_string())?;
    tty.flush().map_err(|err| err.to_string())?;
    let key = read_secret(&mut tty)?;
    writeln!(tty).map_err(|err| err.to_string())?;
    drop(echo);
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
    let saved = save_provider_key(&request.config, &request.provider, &key)?;
    #[cfg(unix)]
    if saved {
        if let Some(token) = handoff {
            crate::acp_terminal_handoff::complete(&request.config, &request.provider, token)
                .map_err(|_| "terminal login handoff is unavailable".to_string())?;
        }
    }
    Ok(saved)
}

pub fn save_provider_key(path: &Path, provider: &str, key: &str) -> Result<bool, String> {
    if key.is_empty() || key.chars().any(char::is_control) {
        return Err("refusing to save an empty credential".into());
    }
    let _lock = lock_credentials(path)?;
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

// A stable sidecar inode covers read-modify-rename across independent workers.
// Locking the replaced config inode would permit lost updates after rename.
fn lock_credentials(path: &Path) -> Result<std::fs::File, String> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let unavailable = || "credential file is unavailable".to_string();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).map_err(|_| unavailable())?;
    let mut name = OsString::from(".");
    name.push(path.file_name().ok_or_else(unavailable)?);
    name.push(".lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(parent.join(name))
        .map_err(|_| unavailable())?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(unavailable());
        }
    }
}

fn set_named_key(
    document: &mut toml_edit::DocumentMut,
    provider: &str,
    key: &str,
) -> Result<(), String> {
    if let Some(array) = document
        .get_mut("providers")
        .and_then(toml_edit::Item::as_array_mut)
    {
        for entry in array.iter_mut() {
            let table = entry
                .as_inline_table_mut()
                .ok_or_else(|| "credential file is unavailable".to_string())?;
            if table.get("id").and_then(toml_edit::Value::as_str) == Some(provider) {
                table.insert("api_key", toml_edit::Value::from(key));
                return Ok(());
            }
        }
        return Err("credential provider is unavailable".into());
    }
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
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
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
    if file
        .write_all(contents.as_bytes())
        .and_then(|_| file.sync_all())
        .is_err()
    {
        let _ = std::fs::remove_file(&tmp);
        return Err("credential file is unavailable".into());
    }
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
    while let Some(byte) = bytes.pop() {
        if byte & 0b1100_0000 != 0b1000_0000 {
            break;
        }
    }
}

#[cfg(unix)]
const GUARDED_SIGNALS: [libc::c_int; 3] = [libc::SIGINT, libc::SIGTERM, libc::SIGHUP];

struct EchoGuard<'a> {
    tty: &'a std::fs::File,
    #[cfg(unix)]
    original: libc::termios,
    #[cfg(unix)]
    previous_actions: [(libc::c_int, libc::sigaction); 3],
}

impl<'a> EchoGuard<'a> {
    fn disable(tty: &'a std::fs::File) -> Result<Self, String> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            let fd = tty.as_raw_fd();
            let mut original = unsafe { std::mem::zeroed::<libc::termios>() };
            if unsafe { libc::tcgetattr(fd, &mut original) } != 0 {
                return Err("terminal login requires a TTY".into());
            }
            let mut raw = original;
            raw.c_lflag &= !(libc::ECHO | libc::ICANON);
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
                return Err("terminal login requires a TTY".into());
            }
            let mut previous_actions = [(0, unsafe { std::mem::zeroed() }); 3];
            unsafe {
                std::ptr::addr_of_mut!(RESTORE_TERM).write(original);
                RESTORE_FD.store(fd, std::sync::atomic::Ordering::SeqCst);
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = restore_echo_and_exit as *const () as usize;
                libc::sigemptyset(&mut sa.sa_mask);
                sa.sa_flags = 0;
                for (slot, sig) in previous_actions.iter_mut().zip(GUARDED_SIGNALS) {
                    let mut prev: libc::sigaction = std::mem::zeroed();
                    libc::sigaction(sig, &sa, &mut prev);
                    *slot = (sig, prev);
                }
            }
            Ok(Self {
                tty,
                original,
                previous_actions,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = tty;
            Err("terminal login requires a TTY".into())
        }
    }
}

impl Drop for EchoGuard<'_> {
    fn drop(&mut self) {
        #[cfg(unix)]
        unsafe {
            use std::os::fd::AsRawFd;
            libc::tcsetattr(self.tty.as_raw_fd(), libc::TCSANOW, &self.original);
            RESTORE_FD.store(-1, std::sync::atomic::Ordering::SeqCst);
            for (sig, prev) in &self.previous_actions {
                libc::sigaction(*sig, prev, std::ptr::null_mut());
            }
        }
    }
}

#[cfg(unix)]
static RESTORE_FD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);
#[cfg(unix)]
static mut RESTORE_TERM: libc::termios = unsafe { std::mem::zeroed() };

#[cfg(unix)]
extern "C" fn restore_echo_and_exit(sig: libc::c_int) {
    let fd = RESTORE_FD.load(std::sync::atomic::Ordering::SeqCst);
    if fd >= 0 {
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, std::ptr::addr_of!(RESTORE_TERM));
        }
    }
    unsafe {
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}
