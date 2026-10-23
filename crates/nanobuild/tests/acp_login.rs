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
    for version in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".nanobuild/config.toml");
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
        let source = nanobuild::acp_auth::AppCredentialSource::with_env_reader(
            Some(path),
            parse(&["nanobuild"]),
            EnvSnapshot::default,
        );
        assert!(acp::CredentialSource::reload(&source, "alpha").is_ok());
    }
}

#[test]
fn first_login_creates_only_the_agents_actual_config_after_consent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".nanobuild/config.toml");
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
    let mut command = Command::new(env!("CARGO_BIN_EXE_nanobuild"));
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

fn pty_login(args: &[String], input: &[u8]) -> (std::process::ExitStatus, bool) {
    pty_login_synced(args, input, None)
}
fn pty_login_synced(
    args: &[String],
    input: &[u8],
    barrier: Option<&std::sync::Barrier>,
) -> (std::process::ExitStatus, bool) {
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
    loop {
        use std::io::Read;
        match master.read(&mut bytes) {
            Ok(0) | Err(_) => break,
            Ok(n) => transcript.extend_from_slice(&bytes[..n]),
        }
    }
    let transcript = String::from_utf8_lossy(&transcript);
    for secret in [
        "FIRST_KEY",
        "新_KEY",
        "PROCESS_KEY_0",
        "PROCESS_KEY_1",
        "secret",
        "partial",
    ] {
        assert!(!transcript.contains(secret), "PTY leaked a credential");
    }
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
        "nanobuild",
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
        nanobuild::TERMINAL_LOGIN_ARG,
        "--provider",
        "default",
        "--config",
        "/tmp/worker-state/.nanobuild/config.toml",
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
        vec![nanobuild::TERMINAL_LOGIN_ARG],
        vec!["--provider", "OTHER"],
    ] {
        let mut bad = args.clone();
        bad.extend(extra.into_iter().map(std::ffi::OsString::from));
        assert!(normalize_terminal_args(&bad).is_err());
    }
}
