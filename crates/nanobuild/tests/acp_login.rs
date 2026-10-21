use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::Command;

use clap::Parser;
use nanobuild::{login_conflict, normalize_terminal_args, save_provider_key, Cli, EnvSnapshot};

fn parse(args: &[&str]) -> Cli {
    Cli::try_parse_from(args).unwrap()
}

#[test]
fn acp_login_is_mutually_exclusive_with_acp_print_prompt_and_resume() {
    for args in [
        [
            "nanobuild",
            "--acp",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ],
        [
            "nanobuild",
            "-p",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
        ],
        [
            "nanobuild",
            "--acp-login",
            "--provider",
            "alpha",
            "--config",
            "c.toml",
            "hello",
        ],
        [
            "nanobuild",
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
    let output = Command::new(env!("CARGO_BIN_EXE_nanobuild"))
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
        "nanobuild".into(),
        "--acp".into(),
        nanobuild::TERMINAL_LOGIN_ARG.into(),
        config.into(),
        "c.toml".into(),
        provider.into(),
        "alpha".into(),
        provider.into(),
        "alpha".into(),
    ])
    .unwrap();
    assert_eq!(ok.provider, "alpha");
    for args in [
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "-p",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "--print",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "--resume",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "--acp-login",
            "--config",
            "c",
            "--provider",
            "alpha",
        ],
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "--config",
            "c",
            "--provider",
            "alpha",
            "hello",
        ],
        vec![
            "nanobuild",
            nanobuild::TERMINAL_LOGIN_ARG,
            "--config",
            "c",
            "--provider",
            "alpha",
            "--provider",
            "beta",
        ],
        vec![
            "nanobuild",
            "--pattern-worker",
            nanobuild::TERMINAL_LOGIN_ARG,
        ],
    ] {
        let owned: Vec<std::ffi::OsString> = args
            .into_iter()
            .map(str::to_string)
            .map(Into::into)
            .collect();
        assert!(normalize_terminal_args(&owned).is_err(), "{owned:?}");
    }
    let output = Command::new(env!("CARGO_BIN_EXE_nanobuild"))
        .args([
            nanobuild::TERMINAL_LOGIN_ARG,
            "--print",
            "--provider",
            "alpha",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
}

#[tokio::test]
async fn login_does_not_save_without_explicit_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "[[providers]]\nid=\"alpha\"\napi_key=\"OLD\"\n# keep\n";
    std::fs::write(&path, original).unwrap();
    let cli = parse(&[
        "nanobuild",
        "--acp-login",
        "--provider",
        "alpha",
        "--config",
        path.to_str().unwrap(),
    ]);
    let code = nanobuild::run(cli, EnvSnapshot::default(), None).await;
    assert_eq!(code, 2);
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
    let args = published_terminal_args().await;
    assert_eq!(args[0], "--_acp-terminal-login-worker");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let original = "[[providers]]\nid=\"beta\"\napi_key=\"BETA_OLD\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n[[providers]]\nid=\"alpha\"\napi_key=\"OLD\"\nbase_url=\"http://127.0.0.1:9/v1\"\nmodels=[{id=\"m\"}]\n";
    std::fs::write(&path, original).unwrap();
    let mut command = vec![
        "--acp".into(),
        "--config".into(),
        path.display().to_string(),
        "--provider".into(),
        "alpha".into(),
    ];
    command.extend(args);
    let (status, echo) = pty_login(&command, "你\u{7f}k\nno\n".as_bytes());
    assert!(!status.success());
    assert!(echo, "cancel must restore echo");
    assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    let (status, echo) = pty_login(&command, b"secret\x03");
    assert_eq!(status.signal(), Some(libc::SIGINT));
    assert!(echo, "SIGINT must restore termios echo");
    assert_eq!(std::fs::read(&path).unwrap(), original.as_bytes());
    let (status, echo) = pty_login(&command, b"NEW_SECRET\nsave\n");
    assert!(status.success(), "{status:?}");
    assert!(echo);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("NEW_SECRET"), "{text}");
    assert!(text.contains("BETA_OLD"), "{text}");
    assert!(
        !text.contains("api_key = \"OLD\"") && !text.contains("api_key=\"OLD\""),
        "{text}"
    );
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let source = nanobuild::acp_auth::AppCredentialSource::new(
        Some(path.clone()),
        parse(&[
            "nanobuild",
            "--provider",
            "alpha",
            "--config",
            path.to_str().unwrap(),
        ]),
    );
    let loaded = acp::CredentialSource::reload(&source, "alpha").expect("reload saved key");
    let config = loaded
        .sampler_config(&protocol::ProviderScope::new(
            protocol::ApiBackend::ChatCompletions,
            "alpha",
            "m",
        ))
        .expect("saved provider reloads");
    assert_eq!(config.api_key.as_deref(), Some("NEW_SECRET"));
}

async fn published_terminal_args() -> Vec<String> {
    use acp::{
        AcpServerOptions, CredentialSource, Gateway, ServerLimits, SessionStorageLayout,
        ShellSessionFactory, WorkspaceProfile,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    struct Absent;
    impl CredentialSource for Absent {
        fn reload(&self, _: &str) -> Result<acp::CredentialState, acp::AuthError> {
            Err(acp::AuthError::AuthRequired)
        }
    }
    let home = tempfile::tempdir().unwrap();
    let factory = std::sync::Arc::new(ShellSessionFactory::new(SessionStorageLayout {
        root: home.path().to_path_buf(),
    }));
    let gateway = Gateway::new(
        factory,
        AcpServerOptions {
            limits: ServerLimits::default(),
            storage: SessionStorageLayout {
                root: home.path().to_path_buf(),
            },
            workspace: WorkspaceProfile {
                namespace: "pty".into(),
                writable_roots: Vec::new(),
            },
            shutdown: tokio_util::sync::CancellationToken::new(),
        },
    );
    gateway
        .install_auth(std::sync::Arc::new(Absent), "alpha")
        .unwrap();
    gateway.set_terminal_login_ready(true);
    let (client, agent) = tokio::io::duplex(64 * 1024);
    let (client_read, mut client_write) = tokio::io::split(client);
    let (agent_read, agent_write) = tokio::io::split(agent);
    tokio::spawn(async move {
        let _ = gateway
            .serve_streams(agent_read.compat(), agent_write.compat_write())
            .await;
    });
    let frame = serde_json::json!({
        "jsonrpc":"2.0","id":"init-1","method":"initialize",
        "params":{"protocolVersion":2,"info":{"name":"pty","version":"0"},"capabilities":{"auth":{"terminal":{}}}}
    });
    let mut bytes = serde_json::to_vec(&frame).unwrap();
    bytes.push(b'\n');
    client_write.write_all(&bytes).await.unwrap();
    let mut lines = BufReader::new(client_read).lines();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let line = tokio::time::timeout_at(deadline, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        if value["id"] == "init-1" {
            let methods = value["result"]["authMethods"].as_array().unwrap();
            let terminal = methods
                .iter()
                .find(|method| method["type"] == "terminal")
                .expect("proof enables the terminal method");
            return terminal["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap().to_string())
                .collect();
        }
    }
}

fn pty_login(args: &[String], input: &[u8]) -> (std::process::ExitStatus, bool) {
    use std::os::unix::io::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    let mut master = 0;
    let mut slave = 0;
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let slave_file = unsafe { std::fs::File::from_raw_fd(slave) };
    let stdout = slave_file.try_clone().unwrap();
    let stderr = slave_file.try_clone().unwrap();
    let mut child = unsafe {
        Command::new(env!("CARGO_BIN_EXE_nanobuild"))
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
    unsafe {
        libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK);
    }
    let mut master = unsafe { std::fs::File::from_raw_fd(master) };
    wait_for_prompt(&master, &mut child);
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
    drop(master);
    let status = wait_child(&mut child);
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

fn wait_for_prompt(master: &std::fs::File, child: &mut std::process::Child) {
    use std::os::unix::io::AsRawFd;
    let _ = master;
    let fd = master.as_raw_fd();
    let start = std::time::Instant::now();
    let mut seen = Vec::new();
    let mut buf = [0u8; 256];
    while start.elapsed() < std::time::Duration::from_secs(3) {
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
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    panic!(
        "terminal prompt was not ready: {}",
        String::from_utf8_lossy(&seen)
    );
}

fn wait_child(child: &mut std::process::Child) -> std::process::ExitStatus {
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > std::time::Duration::from_secs(5) {
            let _ = child.kill();
            return child.wait().unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}
