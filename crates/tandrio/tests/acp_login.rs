use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use clap::Parser;
use tandrio::{login_conflict, normalize_terminal_args, save_provider_key, Cli, EnvSnapshot};

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap()
}

#[test]
fn acp_login_is_mutually_exclusive_with_acp_print_prompt_and_resume() {
    for args in [
        [
            "tandrio",
            "--acp",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ],
        [
            "tandrio",
            "-p",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ],
        [
            "tandrio",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
            "hello",
        ],
        [
            "tandrio",
            "--resume",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ],
    ] {
        let cli = parse(&args);
        assert!(login_conflict(&cli).is_some(), "{args:?}");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .args(["--acp", "--acp-login", "--provider", "alpha"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("acp-login"), "{stderr}");
    assert!(!stderr.contains("API key"));
}

#[test]
fn terminal_worker_rejects_conflicts_and_dedupes_the_same_provider() {
    let config = "--config";
    let provider = "--provider";
    let ok = normalize_terminal_args(&[
        "tandrio".into(),
        tandrio::TERMINAL_LOGIN_ARG.into(),
        config.into(),
        "c.toml".into(),
        provider.into(),
        "alpha".into(),
        provider.into(),
        "alpha".into(),
    ])
    .unwrap();
    assert_eq!(
        ok,
        tandrio::LoginRequest {
            provider: "alpha".into(),
            config: "c.toml".into()
        }
    );
    let with_log_file = normalize_terminal_args(&[
        "tandrio".into(),
        "--log-file".into(),
        "/tmp/tandrio-acp.log".into(),
        tandrio::TERMINAL_LOGIN_ARG.into(),
        config.into(),
        "c.toml".into(),
        provider.into(),
        "alpha".into(),
    ])
    .unwrap();
    assert_eq!(with_log_file, ok);
    for args in [
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "-p",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "--print",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "--resume",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "--acp-login",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "--config",
            "c",
            "--provider",
            "alpha",
            "hello",
        ],
        vec![
            "tandrio",
            tandrio::TERMINAL_LOGIN_ARG,
            "--config",
            "c",
            "--provider",
            "alpha",
            "--provider",
            "beta",
        ],
        vec!["tandrio", "--pattern-worker", tandrio::TERMINAL_LOGIN_ARG],
    ] {
        let owned: Vec<std::ffi::OsString> = args
            .into_iter()
            .map(str::to_string)
            .map(Into::into)
            .collect();
        assert!(normalize_terminal_args(&owned).is_err(), "{owned:?}");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .args([
            tandrio::TERMINAL_LOGIN_ARG,
            "--print",
            "--provider",
            "alpha",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[test]
fn login_does_not_save_without_explicit_confirmation() {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "[[providers]]\nid=\"alpha\"\napi_key=\"OLD\"\n# keep\n";
    std::fs::write(&path, original).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_tandrio"));
    command
        .args([
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            path.to_str().unwrap(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command.output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
}

#[test]
fn explicit_save_changes_only_the_target_provider_and_is_private() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[[providers]]\nid=\"beta\"\napi_key=\"BETA_OLD\"\n[[providers]]\nid=\"alpha\"\napi_key=\"OLD\"\n",
    )
    .unwrap();
    save_provider_key(Path::new(&path), "alpha", "NEW_SECRET").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("NEW_SECRET"));
    assert!(text.contains("BETA_OLD"));
    assert!(!text.contains("api_key=\"OLD\"") && !text.contains("api_key = \"OLD\""));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn terminal_method_args_drive_a_real_pty_login() {
    for version in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".tandrio/config.toml");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "provider=\"alpha\"\n[[providers]]\nid=\"beta\"\napi_key=\"BETA_OLD\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n[[providers]]\nid=\"alpha\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n";
        std::fs::write(&path, original).unwrap();
        let mut command = production_args(dir.path());
        command.extend(published_terminal_args(dir.path(), version, &command));
        let (status, echo) = pty_login(&command, "你\u{7f}k\nno\n".as_bytes());
        assert!(!status.success());
        assert!(echo, "cancel must restore echo");
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
        let (status, echo) = pty_login(&command, b"partial\x04");
        assert!(!status.success());
        assert!(echo, "EOF must restore echo");
        assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
        let (status, echo) = pty_login(&command, b"secret\x03");
        assert_eq!(status.signal(), Some(libc::SIGINT));
        assert!(echo);
        let (status, echo) = pty_login(&command, "你\u{7f}新_KEY\nsave\n".as_bytes());
        assert!(status.success(), "{status:?}");
        assert!(echo);
        let text = std::fs::read_to_string(&path).unwrap();
        let doc: toml::Value = toml::from_str(&text).unwrap();
        assert_eq!(doc["providers"][1]["api_key"].as_str(), Some("新_KEY"));
        assert!(text.contains("BETA_OLD"));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let source = tandrio::acp_auth::AppCredentialSource::with_env_reader(
            Some(path),
            parse(&["tandrio"]),
            EnvSnapshot::default,
        );
        assert!(acp::CredentialSource::reload(&source, "alpha").is_ok());
    }
}

#[test]
fn first_login_creates_only_the_agents_actual_config_after_consent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tandrio/config.toml");
    let mut command = vec![
        "--acp".into(),
        "--acp-state-dir".into(),
        dir.path().display().to_string(),
    ];
    command.extend(published_terminal_args(dir.path(), 1, &command));
    let (status, echo) = pty_login(&command, b"FIRST_KEY\nno\n");
    assert!(!status.success());
    assert!(echo);
    assert!(!path.exists());
    let (status, echo) = pty_login(&command, b"FIRST_KEY\nsave\n");
    assert!(status.success());
    assert!(echo);
    let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(doc["api_key"].as_str(), Some("FIRST_KEY"));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn concurrent_saves_preserve_each_provider_and_existing_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut original = "# retained comment\n".repeat(20000);
    for i in 0..16 {
        original += &format!("[[providers]]\nid=\"p{i}\"\napi_key=\"old\"\n");
    }
    std::fs::write(&path, original).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
    std::thread::scope(|scope| {
        for i in 0..16 {
            let path = &path;
            let barrier = barrier.clone();
            scope.spawn(move || {
                barrier.wait();
                save_provider_key(path, &format!("p{i}"), &format!("NEW_{i}")).unwrap();
            });
        }
    });
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("# retained comment"));
    let doc: toml::Value = toml::from_str(&text).unwrap();
    for i in 0..16 {
        assert_eq!(
            doc["providers"][i]["api_key"].as_str(),
            Some(format!("NEW_{i}").as_str())
        );
    }
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!std::fs::read_dir(dir.path()).unwrap().any(|p| p
        .unwrap()
        .file_name()
        .to_string_lossy()
        .ends_with(".tmp")));
}

fn production_args(state: &Path) -> Vec<String> {
    vec![
        "--acp".into(),
        "--acp-state-dir".into(),
        state.display().to_string(),
        "--model".into(),
        "alpha/m".into(),
        "--bypass".into(),
        "--context-window=64000".into(),
        "--max-turns".into(),
        "2".into(),
    ]
}
fn published_terminal_args(state: &Path, version: u8, args: &[String]) -> Vec<String> {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let mut command = Command::new(env!("CARGO_BIN_EXE_tandrio"));
    command
        .env_clear()
        .env("HOME", state)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let params = if version == 1 {
        serde_json::json!({"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true}}})
    } else {
        serde_json::json!({"protocolVersion":2,"info":{"name":"pty","version":"0"},"capabilities":{"auth":{"terminal":{}}}})
    };
    writeln!(
        stdin,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":params})
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    let value: serde_json::Value = serde_json::from_str(&line).unwrap();
    let terminal = value["result"]["authMethods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["type"] == "terminal")
        .unwrap();
    terminal["args"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

fn test_pty_pair() -> (std::fs::File, std::fs::File) {
    use std::os::unix::io::FromRawFd;

    // Set CLOEXEC atomically: other tests launch workers on concurrent threads.
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC;
    let master_fd = unsafe { libc::posix_openpt(flags) };
    assert!(
        master_fd >= 0,
        "posix_openpt: {}",
        std::io::Error::last_os_error()
    );
    let master = unsafe { std::fs::File::from_raw_fd(master_fd) };
    assert_eq!(
        unsafe { libc::grantpt(master_fd) },
        0,
        "grantpt: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(
        unsafe { libc::unlockpt(master_fd) },
        0,
        "unlockpt: {}",
        std::io::Error::last_os_error()
    );
    unsafe extern "C" {
        fn ptsname_r(fd: libc::c_int, name: *mut libc::c_char, len: libc::size_t) -> libc::c_int;
    }
    let mut name = [0 as libc::c_char; 1024];
    let result = unsafe { ptsname_r(master_fd, name.as_mut_ptr(), name.len()) };
    assert_eq!(result, 0, "ptsname_r returned {result}");
    let slave_fd = unsafe { libc::open(name.as_ptr(), flags) };
    assert!(
        slave_fd >= 0,
        "open PTY slave: {}",
        std::io::Error::last_os_error()
    );
    let slave = unsafe { std::fs::File::from_raw_fd(slave_fd) };
    (master, slave)
}

struct TestChild(std::process::Child);

impl std::ops::Deref for TestChild {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for TestChild {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        if !matches!(self.0.try_wait(), Ok(Some(_))) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

#[test]
fn pty_worker_guard_reaps_on_panic() {
    let child = TestChild(Command::new("/bin/sleep").arg("60").spawn().unwrap());
    let pid = child.id() as libc::pid_t;
    let panic = std::panic::catch_unwind(|| {
        let _child = child;
        panic!("injected test fixture failure");
    });
    assert!(panic.is_err());
    let mut status = 0;
    assert_eq!(
        unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) },
        -1
    );
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ECHILD)
    );
}

#[test]
fn pty_fixture_descriptors_are_close_on_exec() {
    use std::os::unix::io::AsRawFd;
    let (master, slave) = test_pty_pair();
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(
            flags >= 0 && flags & libc::FD_CLOEXEC != 0,
            "PTY descriptor {fd} leaked across exec"
        );
    }
}

fn pty_login(args: &[String], input: &[u8]) -> (std::process::ExitStatus, bool) {
    pty_login_synced(args, input, None)
}
fn pty_login_synced(
    args: &[String],
    input: &[u8],
    barrier: Option<&std::sync::Barrier>,
) -> (std::process::ExitStatus, bool) {
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;
    let (mut master, slave_file) = test_pty_pair();
    let stdout = slave_file.try_clone().unwrap();
    let stderr = slave_file.try_clone().unwrap();
    let child = unsafe {
        Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .args(args)
            .stdin(std::process::Stdio::from(slave_file))
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr))
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()
            .unwrap()
    };
    let mut child = TestChild(child);
    set_nonblocking(&master);
    wait_for_prompt(&master, &mut child);
    if let Some(barrier) = barrier {
        barrier.wait();
    }
    use std::io::Write;
    let start = std::time::Instant::now();
    while master.write_all(input).is_err() {
        if start.elapsed() > std::time::Duration::from_secs(2) {
            panic!("pty did not accept input");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let _ = master.flush();
    let echo = wait_until_echo_restored(master.as_raw_fd());
    let mut transcript = Vec::new();
    let mut bytes = [0; 4096];
    let drain_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let status = loop {
        use std::io::Read;
        match master.read(&mut bytes) {
            Ok(0) => break wait_child(&mut child),
            Ok(n) => transcript.extend_from_slice(&bytes[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if let Some(status) = child.try_wait().unwrap() {
                    loop {
                        match master.read(&mut bytes) {
                            Ok(n) if n > 0 => transcript.extend_from_slice(&bytes[..n]),
                            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                            _ => break,
                        }
                    }
                    break status;
                }
                if std::time::Instant::now() >= drain_deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("pty child did not exit within 10s");
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(_) => break wait_child(&mut child),
        }
    };
    let transcript = String::from_utf8_lossy(&transcript);
    for secret in [
        "FIRST_KEY",
        "PTY_RECONNECT_SECRET",
        "新_KEY",
        "PROCESS_KEY_0",
        "PROCESS_KEY_1",
        "secret",
        "partial",
    ] {
        assert!(!transcript.contains(secret), "PTY leaked a credential");
    }
    drop(master);
    (status, echo)
}

fn wait_until_echo_restored(fd: i32) -> bool {
    let start = std::time::Instant::now();
    let mut term = unsafe { std::mem::zeroed::<libc::termios>() };
    while start.elapsed() < std::time::Duration::from_secs(2) {
        if unsafe { libc::tcgetattr(fd, &mut term) } == 0 && term.c_lflag & libc::ECHO != 0 {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    unsafe { libc::tcgetattr(fd, &mut term) };
    term.c_lflag & libc::ECHO != 0
}

fn set_nonblocking(master: &std::fs::File) {
    use std::os::unix::io::AsRawFd;
    let fd = master.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(
        flags >= 0,
        "PTY get flags: {}",
        std::io::Error::last_os_error()
    );
    assert_eq!(
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
        0,
        "PTY set nonblocking: {}",
        std::io::Error::last_os_error()
    );
}

fn wait_for_prompt(master: &std::fs::File, child: &mut std::process::Child) {
    use std::os::unix::io::AsRawFd;
    let _ = master;
    let fd = master.as_raw_fd();
    let start = std::time::Instant::now();
    let mut seen = Vec::new();
    let mut empty_reads = 0usize;
    let mut read_errors = std::collections::BTreeMap::<i32, usize>::new();
    let mut buf = [0u8; 256];
    while start.elapsed() < std::time::Duration::from_secs(10) {
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "login worker exited before the prompt: {status:?} output={}",
                String::from_utf8_lossy(&seen)
            );
        }
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            seen.extend_from_slice(&buf[..n as usize]);
            if seen.windows(7).any(|window| window == b"API key") {
                return;
            }
        } else if n == 0 {
            empty_reads += 1;
        } else {
            let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            *read_errors.entry(code).or_default() += 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!(
        "terminal prompt was not ready: {} (empty reads: {empty_reads}, read errors: {read_errors:?})",
        String::from_utf8_lossy(&seen)
    );
}

fn wait_child(child: &mut std::process::Child) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("pty child did not exit within 10s");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn save_preserves_inline_provider_metadata_and_other_credentials() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    std::fs::write(&path,"# inline providers\nproviders=[{id=\"alpha\",base_url=\"https://a.invalid\",api_key=\"OLD\"},{id=\"beta\",api_key=\"KEEP\"}]\n").unwrap();
    save_provider_key(&path, "alpha", "NEW").unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    let doc: toml::Value = toml::from_str(&text).unwrap();
    assert_eq!(doc["providers"][0]["api_key"].as_str(), Some("NEW"));
    assert_eq!(
        doc["providers"][0]["base_url"].as_str(),
        Some("https://a.invalid")
    );
    assert_eq!(doc["providers"][1]["api_key"].as_str(), Some("KEEP"));
    assert!(text.contains("# inline providers"));
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn public_pty_login_does_not_start_an_async_worker_pool() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let (master, slave) = test_pty_pair();
    let stdout = slave.try_clone().unwrap();
    let stderr = slave.try_clone().unwrap();
    let child = unsafe {
        Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .env("TOKIO_WORKER_THREADS", "4")
            .args(["--acp-login", "--provider", "alpha", "--config"])
            .arg(dir.path().join("config.toml"))
            .stdin(std::process::Stdio::from(slave))
            .stdout(std::process::Stdio::from(stdout))
            .stderr(std::process::Stdio::from(stderr))
            .pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            })
            .spawn()
            .unwrap()
    };
    let mut child = TestChild(child);
    set_nonblocking(&master);
    wait_for_prompt(&master, &mut child);
    #[cfg(target_os = "macos")]
    let threads = {
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of_val(&info);
        let read = unsafe {
            libc::proc_pidinfo(
                child.id() as i32,
                4,
                0,
                (&mut info as *mut libc::proc_taskinfo).cast(),
                size as i32,
            )
        };
        assert_eq!(read, size as i32);
        info.pti_threadnum as usize
    };
    #[cfg(target_os = "linux")]
    let threads = std::fs::read_dir(format!("/proc/{}/task", child.id()))
        .unwrap()
        .count();
    child.kill().unwrap();
    let _ = child.wait().unwrap();
    assert_eq!(
        threads, 1,
        "synchronous terminal login must not start Tokio workers"
    );
}

#[test]
fn separate_terminal_workers_save_concurrently_without_losing_updates() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.toml");
    let text=format!("{}[[providers]]\nid=\"p0\"\napi_key=\"OLD0\"\n[[providers]]\nid=\"p1\"\napi_key=\"OLD1\"\n","# preserved\n".repeat(20000));
    std::fs::write(&path, text).unwrap();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        for i in 0..2 {
            let path = &path;
            let barrier = &barrier;
            scope.spawn(move || {
                let args = vec![
                    "--acp-login".into(),
                    "--config".into(),
                    path.display().to_string(),
                    "--provider".into(),
                    format!("p{i}"),
                ];
                let (status, echo) = pty_login_synced(
                    &args,
                    format!("PROCESS_KEY_{i}\nsave\n").as_bytes(),
                    Some(barrier),
                );
                assert!(status.success());
                assert!(echo);
            });
        }
    });
    let doc: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for i in 0..2 {
        assert_eq!(
            doc["providers"][i]["api_key"].as_str(),
            Some(format!("PROCESS_KEY_{i}").as_str())
        );
    }
}

#[test]
fn terminal_worker_validates_every_supported_startup_flag_and_rejects_conflicts() {
    let valid = [
        "tandrio",
        "--acp",
        "--acp-state-dir",
        "/tmp/worker-state",
        "--api",
        "messages",
        "--base-url",
        "http://127.0.0.1:9",
        "--model",
        "m",
        "--context-window",
        "32000",
        "--max-completion-tokens",
        "1024",
        "--auto-compact-threshold",
        "80",
        "--max-turns",
        "2",
        "--accept-edits",
        "--yolo",
        tandrio::TERMINAL_LOGIN_ARG,
        "--provider",
        "default",
        "--config",
        "/tmp/worker-state/.tandrio/config.toml",
    ];
    let args: Vec<std::ffi::OsString> = valid.iter().map(Into::into).collect();
    assert!(normalize_terminal_args(&args).is_ok());
    for extra in [
        vec!["--config", "/tmp/wrong-config"],
        vec!["--acp-state-dir", "/tmp/other"],
        vec!["--model", "different"],
        vec!["--max-turns", "0"],
        vec!["--print"],
        vec!["--resume=latest"],
        vec!["prompt"],
        vec!["--unknown"],
        vec![tandrio::TERMINAL_LOGIN_ARG],
        vec!["--provider", "OTHER"],
    ] {
        let mut bad = args.clone();
        bad.extend(extra.into_iter().map(std::ffi::OsString::from));
        assert!(normalize_terminal_args(&bad).is_err());
    }
}

/// Probe the actual restarted stdio process without sending agent-style login.
fn terminal_login_reconnect_probe(
    state: &Path,
    version: u8,
    logout: bool,
) -> Vec<serde_json::Value> {
    terminal_login_reconnect_from(state, version, logout, false)
}

fn terminal_login_reconnect_from(
    state: &Path,
    version: u8,
    logout: bool,
    other_launcher: bool,
) -> Vec<serde_json::Value> {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let mut command = if other_launcher {
        let mut wrapper = Command::new("/bin/sh");
        wrapper.args([
            "-c",
            "\"$@\"; status=$?; exit \"$status\"",
            "acp-other-launcher",
            env!("CARGO_BIN_EXE_tandrio"),
        ]);
        wrapper
    } else {
        Command::new(env!("CARGO_BIN_EXE_tandrio"))
    };
    let mut child = command
        .env_clear()
        .env("HOME", state)
        .args(production_args(state))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u32, method: &str, params: serde_json::Value| {
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0, "ACP stdout closed");
            let frame: serde_json::Value =
                serde_json::from_str(&line).expect("ACP stdout must be JSON");
            if frame["id"] == id {
                return frame;
            }
        }
    };
    let init = if version == 1 {
        serde_json::json!({"protocolVersion":1,"clientInfo":{"name":"pty-reconnect","version":"1"},"clientCapabilities":{"auth":{"terminal":true}}})
    } else {
        serde_json::json!({"protocolVersion":2,"info":{"name":"pty-reconnect","version":"1"},"capabilities":{"auth":{"terminal":{}}}})
    };
    let mut replies = vec![call(1, "initialize", init)];
    replies.push(call(2, "session/list", serde_json::json!({})));
    replies.push(call(
        3,
        "session/new",
        serde_json::json!({"cwd":state,"mcpServers":[]}),
    ));
    if logout {
        replies.push(call(
            4,
            if version == 1 {
                "logout"
            } else {
                "auth/logout"
            },
            serde_json::json!({}),
        ));
        replies.push(call(5, "session/list", serde_json::json!({})));
        replies.push(call(
            6,
            "session/new",
            serde_json::json!({"cwd":state,"mcpServers":[]}),
        ));
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "ACP process did not close cleanly");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PTY_RECONNECT_SECRET"));
    replies
}

fn terminal_login_grants_only_after_save_and_reconnect(version: u8) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tandrio/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = "provider=\"alpha\"\n[[providers]]\nid=\"alpha\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n";
    std::fs::write(&path, original).unwrap();
    let before = terminal_login_reconnect_probe(dir.path(), version, false);
    assert_eq!(before[1]["error"]["code"], -32000, "{:?}", before[1]);
    assert_eq!(before[2]["error"]["code"], -32000, "{:?}", before[2]);
    let mut cancelled = production_args(dir.path());
    cancelled.extend(published_terminal_args(dir.path(), version, &cancelled));
    let (status, echo) = pty_login(&cancelled, b"PTY_RECONNECT_SECRET\nno\n");
    assert!(!status.success() && echo);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
    let after_cancel = terminal_login_reconnect_probe(dir.path(), version, false);
    assert_eq!(
        after_cancel[1]["error"]["code"], -32000,
        "{:?}",
        after_cancel[1]
    );
    assert_eq!(
        after_cancel[2]["error"]["code"], -32000,
        "{:?}",
        after_cancel[2]
    );
    let mut accepted = production_args(dir.path());
    accepted.extend(published_terminal_args(dir.path(), version, &accepted));
    let (status, echo) = pty_login(&accepted, b"PTY_RECONNECT_SECRET\nsave\n");
    assert!(status.success() && echo);
    let wrong_launcher = terminal_login_reconnect_from(dir.path(), version, false, true);
    assert_eq!(
        wrong_launcher[1]["error"]["code"], -32000,
        "a different launcher must not claim login: {:?}",
        wrong_launcher[1]
    );
    assert_eq!(
        wrong_launcher[2]["error"]["code"], -32000,
        "a different launcher must not create a session: {:?}",
        wrong_launcher[2]
    );
    let connected = terminal_login_reconnect_probe(dir.path(), version, true);
    assert!(
        connected[1].get("result").is_some(),
        "terminal login must authorize list after reconnect: {:?}",
        connected[1]
    );
    assert!(
        connected[2].get("result").is_some(),
        "terminal login must authorize new after reconnect: {:?}",
        connected[2]
    );
    assert!(
        connected[3].get("result").is_some(),
        "logout failed: {:?}",
        connected[3]
    );
    assert_eq!(
        connected[4]["error"]["code"], -32000,
        "logout must revoke list: {:?}",
        connected[4]
    );
    assert_eq!(
        connected[5]["error"]["code"], -32000,
        "logout must revoke new: {:?}",
        connected[5]
    );
    let after_logout = terminal_login_reconnect_probe(dir.path(), version, false);
    assert_eq!(
        after_logout[1]["error"]["code"], -32000,
        "the handoff must not be reusable: {:?}",
        after_logout[1]
    );
    assert_eq!(
        after_logout[2]["error"]["code"], -32000,
        "the handoff must not be reusable: {:?}",
        after_logout[2]
    );
}

fn terminal_login_live_connection(version: u8, check_sibling: bool) {
    use std::io::{BufRead, Write};
    use std::process::Stdio;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".tandrio/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "provider=\"alpha\"\n[[providers]]\nid=\"alpha\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n").unwrap();
    let base_args = production_args(dir.path());
    let mut child = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env_clear()
        .env("HOME", dir.path())
        .args(&base_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut reader = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut call = |id: u32, method: &str, params: serde_json::Value| {
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        stdin.flush().unwrap();
        loop {
            let mut line = String::new();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0, "ACP stdout closed");
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["id"] == id {
                return frame;
            }
        }
    };
    let params = if version == 1 {
        serde_json::json!({"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true}}})
    } else {
        serde_json::json!({"protocolVersion":2,"info":{"name":"live-pty","version":"1"},"capabilities":{"auth":{"terminal":{}}}})
    };
    let init = call(1, "initialize", params);
    let terminal = init["result"]["authMethods"]
        .as_array()
        .unwrap()
        .iter()
        .find(|method| method["type"] == "terminal")
        .unwrap();
    let mut login_args = base_args;
    login_args.extend(
        terminal["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string()),
    );
    let before = call(2, "session/list", serde_json::json!({}));
    let (status, echo) = pty_login(&login_args, b"PTY_RECONNECT_SECRET\nsave\n");
    assert!(status.success() && echo);
    let sibling = check_sibling.then(|| terminal_login_reconnect_probe(dir.path(), version, false));
    let after = call(3, "session/list", serde_json::json!({}));
    let new_session = call(
        4,
        "session/new",
        serde_json::json!({"cwd":dir.path(),"mcpServers":[]}),
    );
    let logout = call(
        5,
        if version == 1 {
            "logout"
        } else {
            "auth/logout"
        },
        serde_json::json!({}),
    );
    let after_logout = call(6, "session/list", serde_json::json!({}));
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PTY_RECONNECT_SECRET"));
    assert_eq!(before["error"]["code"], -32000);
    if let Some(sibling) = sibling {
        assert_eq!(
            sibling[1]["error"]["code"], -32000,
            "another live connection must not claim this login: {:?}",
            sibling[1]
        );
        assert_eq!(
            sibling[2]["error"]["code"], -32000,
            "another live connection must remain unauthorized: {:?}",
            sibling[2]
        );
    }
    assert!(
        after.get("result").is_some(),
        "terminal login must authorize the issuing connection: {after:?}"
    );
    assert!(
        new_session.get("result").is_some(),
        "the issuing connection must create a session after login: {new_session:?}"
    );
    assert!(logout.get("result").is_some());
    assert_eq!(after_logout["error"]["code"], -32000);
}

#[test]
fn terminal_login_authorizes_the_live_v1_and_v2_connection() {
    for version in [1, 2] {
        terminal_login_live_connection(version, false);
    }
}

#[test]
fn terminal_login_cannot_be_claimed_by_another_live_v1_or_v2_connection() {
    for version in [1, 2] {
        terminal_login_live_connection(version, true);
    }
}

#[test]
fn terminal_login_reconnect_v1_is_scoped_and_one_use() {
    terminal_login_grants_only_after_save_and_reconnect(1);
}

#[test]
fn terminal_login_reconnect_v2_is_scoped_and_one_use() {
    terminal_login_grants_only_after_save_and_reconnect(2);
}
