//! Process boundary regressions: no real credentials or external HTTP.
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};
struct Agent {
    child: Child,
    frames: mpsc::Receiver<Value>,
    stderr: Option<std::thread::JoinHandle<String>>,
    id: u64,
}
impl Agent {
    fn spawn(home: &Path, env_key: Option<&str>) -> Self {
        Self::spawn_at(home, env_key, None)
    }
    fn spawn_at(home: &Path, env_key: Option<&str>, endpoint: Option<&str>) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tandrio"));
        cmd.env_clear()
            .env("HOME", home)
            .env("PATH", "/usr/bin:/bin")
            .args(["--acp", "--acp-state-dir"])
            .arg(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(key) = env_key {
            cmd.env("TANDRIO_API_KEY", key);
        }
        if let Some(endpoint) = endpoint {
            cmd.env("TANDRIO_BASE_URL", endpoint);
        }
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut stderr = child.stderr.take().unwrap();
        let (tx, frames) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap();
                if tx
                    .send(serde_json::from_str(&line).expect("stdout must be ACP"))
                    .is_err()
                {
                    break;
                }
            }
        });
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            stderr.read_to_string(&mut text).unwrap();
            text
        });
        Self {
            child,
            frames,
            stderr: Some(stderr),
            id: 0,
        }
    }
    fn call(&mut self, method: &str, params: Value) -> Value {
        self.id += 1;
        let request = json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params});
        let input = self.child.stdin.as_mut().unwrap();
        writeln!(input, "{request}").unwrap();
        input.flush().unwrap();
        loop {
            let frame = self
                .frames
                .recv_timeout(Duration::from_secs(10))
                .expect("agent must respond");
            if frame["id"] == self.id {
                return frame;
            }
        }
    }
    fn init(&mut self, v: u8) -> Value {
        self.call("initialize", if v==1 { json!({"protocolVersion":1,"clientCapabilities":{"auth":{"terminal":true}}}) } else {json!({"protocolVersion":2,"info":{"name":"entrypoint-test","version":"0"},"capabilities":{"auth":{"terminal":{}}}})})
    }
    fn close(mut self) -> String {
        drop(self.child.stdin.take());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("acp child process did not exit within 5s after closing stdin");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "acp child exited with {status}");
        self.stderr.take().unwrap().join().unwrap()
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
fn config(home: &Path, text: &str) {
    std::fs::create_dir_all(home.join(".tandrio")).unwrap();
    std::fs::write(home.join(".tandrio/config.toml"), text).unwrap();
}
fn login(v: u8) -> &'static str {
    if v == 1 {
        "authenticate"
    } else {
        "auth/login"
    }
}
fn logout(v: u8) -> &'static str {
    if v == 1 {
        "logout"
    } else {
        "auth/logout"
    }
}
#[test]
fn strict_toml_acp_requires_string_profile_name() {
    let dir = tempfile::tempdir().unwrap();
    let text = "[[acp.workspace_profiles]]\nname = 2026-12-09\nnamespace = 'native'\n";
    let err = tandrio::load_acp_config(Some(text), dir.path(), None).unwrap_err();
    assert_eq!(err, tandrio::ConfigError::BadAcp("invalid [acp]".into()));

    let text = "[[acp.workspace_profiles]]\nname = '2026-12-09'\nnamespace = 'native'\n";
    let cfg = tandrio::load_acp_config(Some(text), dir.path(), None).unwrap();
    assert_eq!(cfg.active().unwrap().name, "2026-12-09");
}

#[test]
fn strict_toml_acp_ignores_unrelated_table() {
    let dir = tempfile::tempdir().unwrap();
    let text = r#"
[acp.limits]
frame_bytes = 201326592

[unrelated]
"$__toml_private_datetime" = "ordinary string"
"#;
    let cfg = tandrio::load_acp_config(Some(text), dir.path(), None).unwrap();
    assert_eq!(cfg.limits.frame_bytes, 201_326_592);
}

#[test]
fn empty_home_and_missing_credentials_initialize_without_http() {
    for v in [1, 2] {
        for named in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            if named {
                config(home.path(),&format!("provider=\"alpha\"\n[[providers]]\nid=\"alpha\"\nbase_url=\"http://{}/v1\"\nmodels=[{{id=\"m\"}}]\n",listener.local_addr().unwrap()));
            }
            let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
            let mut agent =
                Agent::spawn_at(home.path(), None, (!named).then_some(endpoint.as_str()));
            let init = agent.init(v);
            assert!(init.get("result").is_some(), "{init}");
            assert!(init["result"]["authMethods"]
                .as_array()
                .unwrap()
                .iter()
                .any(|m| m["type"] == "terminal"));
            let auth = agent.call(login(v), json!({"methodId":"configured_credentials"}));
            assert_eq!(auth["error"]["code"], -32000, "{auth}");
            for method in ["session/new", "session/list"] {
                let response = agent.call(
                    method,
                    if method == "session/new" {
                        json!({"cwd":home.path(),"mcpServers":[]})
                    } else {
                        json!({})
                    },
                );
                assert_eq!(response["error"]["code"], -32000, "{response}");
            }
            assert!(
                !home.path().join(".tandrio/sessions").exists(),
                "unauthorized request persisted a session"
            );
            agent.close();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock
            );
        }
    }
}
#[test]
fn environment_only_login_and_revocation_gate_new_and_list() {
    for v in [1, 2] {
        let home = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let mut agent = Agent::spawn_at(
            home.path(),
            Some("SYNTHETIC_ENV_CREDENTIAL"),
            Some(&endpoint),
        );
        let init = agent.init(v);
        assert!(init.get("result").is_some(), "{init}");
        let request = json!({"cwd":home.path(),"mcpServers":[]});
        for method in ["session/new", "session/list"] {
            let response = agent.call(
                method,
                if method == "session/new" {
                    request.clone()
                } else {
                    json!({})
                },
            );
            assert_eq!(response["error"]["code"], -32000, "{response}");
        }
        let auth = agent.call(login(v), json!({"methodId":"configured_credentials"}));
        assert!(auth.get("result").is_some(), "{auth}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        // Session creation may discover metadata after authorization. Keep that
        // separate from the initialize/login zero-HTTP contract, on loopback.
        drop(listener);
        let created = agent.call("session/new", request.clone());
        assert!(created.get("result").is_some(), "{created}");
        let listed = agent.call("session/list", json!({}));
        assert!(listed.get("result").is_some(), "{listed}");
        let out = agent.call(logout(v), json!({}));
        assert!(out.get("result").is_some(), "{out}");
        for method in ["session/new", "session/list"] {
            let response = agent.call(
                method,
                if method == "session/new" {
                    request.clone()
                } else {
                    json!({})
                },
            );
            assert_eq!(response["error"]["code"], -32000, "{response}");
        }
        assert!(!home.path().join(".tandrio/config.toml").exists());
        assert!(!agent.close().contains("SYNTHETIC_ENV_CREDENTIAL"));
    }
}
#[test]
fn startup_diagnostics_do_not_disclose_raw_toml_or_invalid_urls() {
    for text in [
        "api_key = \"STARTUP_SECRET\" invalid",
        "api_key=\"STARTUP_SECRET\"\nbase_url=\"ftp://user:STARTUP_SECRET@example.invalid\"",
        "api_key=\"STARTUP_SECRET\"\n[acp]\nprofile=42",
    ] {
        let home = tempfile::tempdir().unwrap();
        config(home.path(), text);
        let output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
            .env_clear()
            .env("HOME", home.path())
            .args(["--acp", "--acp-state-dir"])
            .arg(home.path())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("STARTUP_SECRET"), "{stderr}");
        assert!(stderr.contains("configuration"), "{stderr}");
    }
}

#[test]
fn invalid_mcp_configuration_diagnostic_does_not_disclose_secret_values() {
    let home = tempfile::tempdir().unwrap();
    config(
        home.path(),
        "auth=\"none\"\n[mcp_servers.invalid]\ncommand=\"echo\"\nenv=\"MCP_STARTUP_SECRET\"\n",
    );
    let mut agent = Agent::spawn(home.path(), None);
    let init = agent.init(1);
    assert!(init.get("result").is_some(), "{init}");
    let stderr = agent.close();
    assert!(!stderr.contains("MCP_STARTUP_SECRET"), "{stderr}");
    assert!(stderr.contains("MCP") || stderr.contains("mcp"));
}

#[test]
fn login_reload_preserves_configuration_and_io_errors_without_http() {
    let mut mismatches = Vec::new();
    for v in [1, 2] {
        for (case, expected) in [
            ("toml", -32602),
            ("url", -32602),
            ("directory", -32603),
            ("missing", -32000),
        ] {
            let home = tempfile::tempdir().unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
            config(home.path(), &format!("base_url={endpoint:?}\n"));
            let mut agent = Agent::spawn(home.path(), None);
            let init = agent.init(v);
            assert!(init.get("result").is_some(), "v{v} {case}: {init}");
            let path = home.path().join(".tandrio/config.toml");
            match case {
                "toml" => config(home.path(), "api_key=\"RELOAD_SECRET_CANARY\" invalid"),
                "url" => config(home.path(), "api_key=\"RELOAD_SECRET_CANARY\"\nbase_url=\"ftp://user:RELOAD_SECRET_CANARY@example.invalid/v1\""),
                "directory" => {
                    std::fs::remove_file(&path).unwrap();
                    std::fs::create_dir(&path).unwrap();
                }
                "missing" => std::fs::remove_file(&path).unwrap(),
                _ => unreachable!(),
            }
            let response = agent.call(login(v), json!({"methodId":"configured_credentials"}));
            let stderr = agent.close();
            assert!(
                !response.to_string().contains("RELOAD_SECRET_CANARY"),
                "{response}"
            );
            assert!(!stderr.contains("RELOAD_SECRET_CANARY"), "{stderr}");
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "v{v} {case}: initialize/login must not request a model or discovery"
            );
            if response["error"]["code"] != expected {
                mismatches.push(format!("v{v} {case}: expected {expected}, got {response}"));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}
