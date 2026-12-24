use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

struct MockSseServer {
    url: String,
    replies: Mutex<VecDeque<String>>,
}

impl MockSseServer {
    async fn spawn(replies: impl IntoIterator<Item = String>) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(Self {
            url: format!("http://127.0.0.1:{port}/v1"),
            replies: Mutex::new(replies.into_iter().collect()),
        });
        let serve = Arc::clone(&server);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let srv = Arc::clone(&serve);
                tokio::spawn(async move {
                    let _ = handle_http(socket, srv).await;
                });
            }
        });
        server
    }
}

async fn handle_http(socket: TcpStream, server: Arc<MockSseServer>) -> std::io::Result<()> {
    let mut reader = BufReader::new(socket);
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            return Ok(());
        }
        if line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
    }
    let request_line = headers.first().cloned().unwrap_or_default();
    let path = request_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .to_string();
    let content_length = headers
        .iter()
        .find_map(|h| {
            h.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|v| v.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).await?;
    }
    let mut socket = reader.into_inner();
    if path.ends_with("/models") {
        let payload = br#"{"data":[]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.write_all(payload).await?;
        return socket.shutdown().await;
    }

    let text = server
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or_else(|| "ok".into());
    let chunk = json!({
        "choices": [{
            "index": 0,
            "delta": {"content": text},
            "finish_reason": Value::Null
        }]
    });
    let sse = format!(
        "data: {chunk}\n\ndata: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
        sse.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await
}

fn git(dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("git should run")
}

fn write_test_config_in_dir(cfg_dir: &Path, base_url: &str, trusted_root: Option<&Path>) {
    std::fs::create_dir_all(cfg_dir).unwrap();
    let mut content = format!(
        "api = \"chat_completions\"\nbase_url = \"{base_url}\"\napi_key = \"test-key\"\nmodel = \"gpt-5\"\n"
    );
    if let Some(root) = trusted_root {
        content.push_str(&format!(
            "\n[workspace]\ntrusted_roots = [{:?}]\n",
            root.to_string_lossy()
        ));
    }
    std::fs::write(cfg_dir.join("config.toml"), content).unwrap();
}

fn write_test_config(home: &Path, base_url: &str, trusted_root: Option<&Path>) {
    write_test_config_in_dir(&home.join(".tandrio"), base_url, trusted_root);
}

#[test]
fn cli_worktree_conflicts_with_resume_exits_2() {
    let output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .args(["--worktree", "--resume"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--worktree"),
        "expected conflict mentioning --worktree: {stderr}"
    );
}

#[test]
fn cli_worktree_outside_git_repo_exits_2() {
    let home = tempfile::tempdir().unwrap();
    let non_git = tempfile::tempdir().unwrap();
    write_test_config(home.path(), "http://127.0.0.1:9/v1", None);

    let output = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .current_dir(non_git.path())
        .env("HOME", home.path())
        .args(["--worktree", "-p", "hello"])
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not in a git repository"),
        "expected git repo error, got: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_worktree_headless_e2e_subdir_list_and_prune() {
    let home_dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(home_dir.path()).unwrap();
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();

    assert!(git(&repo, &["init"]).status.success());
    assert!(git(&repo, &["config", "user.email", "test@example.com"])
        .status
        .success());
    assert!(git(&repo, &["config", "user.name", "Test User"])
        .status
        .success());
    let subdir = repo.join("crates").join("app");
    std::fs::create_dir_all(&subdir).unwrap();
    std::fs::write(subdir.join("README.md"), "# app\n").unwrap();
    std::fs::write(repo.join(".gitignore"), ".env\nnode_modules/\n").unwrap();
    std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
    assert!(git(&repo, &["add", "."]).status.success());
    assert!(git(&repo, &["commit", "-m", "initial"]).status.success());

    // Ignored files/dirs in source repo.
    std::fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
    std::fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    std::fs::write(
        repo.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();

    let server = MockSseServer::spawn(["wt-ok".to_string()]).await;
    write_test_config(&home, &server.url, Some(&repo));

    let run_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .current_dir(&subdir)
        .env("HOME", &home)
        .args(["--worktree", "-p", "hello"])
        .output()
        .unwrap();
    let run_stderr = String::from_utf8_lossy(&run_out.stderr).into_owned();
    let run_stdout = String::from_utf8_lossy(&run_out.stdout).into_owned();
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stdout={run_stdout:?}\nstderr={run_stderr}"
    );
    assert_eq!(run_stdout, "wt-ok\n");
    assert!(
        run_stderr.contains("Started in worktree ") && run_stderr.contains("crates/app"),
        "expected worktree notice with subdir on stderr: {run_stderr}"
    );

    // `tandrio worktree list --json`
    let list_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .args(["worktree", "list", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        list_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let entries: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let arr = entries.as_array().expect("list JSON array");
    assert_eq!(arr.len(), 1, "expected 1 managed worktree: {arr:?}");
    let entry = &arr[0];
    let wt_root = PathBuf::from(entry["root"].as_str().unwrap());
    assert_eq!(entry["status"]["kind"], "verified");
    assert_eq!(
        PathBuf::from(entry["status"]["source_root"].as_str().unwrap()),
        repo
    );
    assert_eq!(entry["status"]["dirty"], true);
    assert_eq!(entry["status"]["head_ref"]["kind"], "referenced");
    assert!(
        !entry["owner_session_ids"].as_array().unwrap().is_empty(),
        "expected active owner session: {entry:?}"
    );
    assert_eq!(
        std::fs::read_to_string(wt_root.join(".env")).unwrap(),
        "SECRET=1\n",
        ".worktreeinclude file should be copied to worktree root"
    );
    assert!(
        wt_root.join("crates/app/README.md").is_file(),
        "subdir layout should exist in worktree"
    );

    // `tandrio worktree prune --dry-run --json`: retained due to active owner session.
    let dry_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .args(["worktree", "prune", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(dry_out.status.code(), Some(0));
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert!(dry_json["would_remove"].as_array().unwrap().is_empty());
    assert_eq!(dry_json["retained"].as_array().unwrap().len(), 1);
    assert!(
        dry_json["retained"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("still owned by session"),
        "expected owner session retention reason: {dry_json:?}"
    );

    // Explicitly discard the fixture copies before testing clean removal.
    std::fs::remove_file(wt_root.join(".env")).unwrap();
    if wt_root.join("node_modules").exists() {
        std::fs::remove_dir_all(wt_root.join("node_modules")).unwrap();
    }
    // Delete stored session files, then `tandrio worktree prune --json` removes the clean worktree.
    std::fs::remove_dir_all(home.join(".tandrio/sessions")).unwrap();
    let prune_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .args(["worktree", "prune", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        prune_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&prune_out.stderr)
    );
    let prune_json: Value = serde_json::from_slice(&prune_out.stdout).unwrap();
    assert_eq!(prune_json["removed"].as_array().unwrap().len(), 1);
    assert!(!wt_root.exists(), "pruned worktree directory must be gone");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_worktree_custom_tandrio_home_e2e() {
    let home_dir = tempfile::tempdir().unwrap();
    let home = std::fs::canonicalize(home_dir.path()).unwrap();
    let tandrio_home_dir = tempfile::tempdir().unwrap();
    let tandrio_home = std::fs::canonicalize(tandrio_home_dir.path()).unwrap();
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = std::fs::canonicalize(repo_dir.path()).unwrap();

    assert!(git(&repo, &["init"]).status.success());
    assert!(git(&repo, &["config", "user.email", "test@example.com"])
        .status
        .success());
    assert!(git(&repo, &["config", "user.name", "Test User"])
        .status
        .success());
    std::fs::write(repo.join("README.md"), "# app\n").unwrap();
    std::fs::write(repo.join(".gitignore"), ".env\n").unwrap();
    std::fs::write(repo.join(".worktreeinclude"), ".env\n").unwrap();
    assert!(git(&repo, &["add", "."]).status.success());
    assert!(git(&repo, &["commit", "-m", "initial"]).status.success());
    std::fs::write(repo.join(".env"), "CUSTOM_HOME=1\n").unwrap();

    let server = MockSseServer::spawn(["wt-custom-home".to_string()]).await;
    write_test_config_in_dir(&tandrio_home, &server.url, Some(&repo));

    let run_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .current_dir(&repo)
        .env("HOME", &home)
        .env("TANDRIO_HOME", &tandrio_home)
        .args(["--worktree", "-p", "hello"])
        .output()
        .unwrap();
    let run_stderr = String::from_utf8_lossy(&run_out.stderr).into_owned();
    let run_stdout = String::from_utf8_lossy(&run_out.stdout).into_owned();
    assert_eq!(
        run_out.status.code(),
        Some(0),
        "stdout={run_stdout:?}\nstderr={run_stderr}"
    );
    assert_eq!(run_stdout, "wt-custom-home\n");
    assert!(
        run_stderr.contains("Started in worktree "),
        "expected worktree notice on stderr: {run_stderr}"
    );
    assert!(
        !home.join(".tandrio").exists(),
        "custom TANDRIO_HOME must not write into $HOME/.tandrio"
    );

    let list_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .env("TANDRIO_HOME", &tandrio_home)
        .args(["worktree", "list", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        list_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let entries: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let arr = entries.as_array().expect("list JSON array");
    assert_eq!(arr.len(), 1, "expected 1 managed worktree: {arr:?}");
    let entry = &arr[0];
    let wt_root = PathBuf::from(entry["root"].as_str().unwrap());
    assert!(
        wt_root.starts_with(tandrio_home.join("worktrees")),
        "expected worktree under TANDRIO_HOME/worktrees, got: {}",
        wt_root.display()
    );
    assert_eq!(entry["status"]["kind"], "verified");
    assert_eq!(
        PathBuf::from(entry["status"]["source_root"].as_str().unwrap()),
        repo
    );
    assert_eq!(entry["status"]["dirty"], true);
    assert_eq!(entry["status"]["head_ref"]["kind"], "referenced");
    assert!(
        !entry["owner_session_ids"].as_array().unwrap().is_empty(),
        "expected active owner session: {entry:?}"
    );
    assert_eq!(
        std::fs::read_to_string(wt_root.join(".env")).unwrap(),
        "CUSTOM_HOME=1\n"
    );

    let dry_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .env("TANDRIO_HOME", &tandrio_home)
        .args(["worktree", "prune", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert_eq!(dry_out.status.code(), Some(0));
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert!(dry_json["would_remove"].as_array().unwrap().is_empty());
    assert_eq!(dry_json["retained"].as_array().unwrap().len(), 1);
    assert!(
        dry_json["retained"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("still owned by session"),
        "expected owner session retention reason: {dry_json:?}"
    );

    std::fs::remove_file(wt_root.join(".env")).unwrap();
    std::fs::remove_dir_all(tandrio_home.join("sessions")).unwrap();
    let prune_out = Command::new(env!("CARGO_BIN_EXE_tandrio"))
        .env("HOME", &home)
        .env("TANDRIO_HOME", &tandrio_home)
        .args(["worktree", "prune", "--json"])
        .output()
        .unwrap();
    assert_eq!(
        prune_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&prune_out.stderr)
    );
    let prune_json: Value = serde_json::from_slice(&prune_out.stdout).unwrap();
    let removed = prune_json["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(PathBuf::from(removed[0].as_str().unwrap()), wt_root);
    assert!(!wt_root.exists(), "pruned worktree directory must be gone");
    assert!(
        !home.join(".tandrio").exists(),
        "custom TANDRIO_HOME prune must not touch $HOME/.tandrio"
    );
}
