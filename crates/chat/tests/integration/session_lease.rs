use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use chat::{
    arm_writer_pause_for_test, session_write_lock_path, ChatStateHandle, SessionWriteLease,
    WriterPause,
};

fn foreign_probe(path: &Path, op: &str) -> Result<(), String> {
    let mut child = Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "session_lease::lease_process_probe",
            "--test-threads=1",
        ])
        .env("CHAT_SESSION_LEASE_PROBE", path)
        .env("CHAT_SESSION_LEASE_OP", op)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output = child.spawn().unwrap().wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match output.status.code() {
        Some(0) => Ok(()),
        Some(2) => Err(format!("writer active\n{stdout}{stderr}")),
        other => panic!("lease probe {op} status {other:?}\n{stdout}{stderr}"),
    }
}

struct ChildGuard(std::process::Child);

impl ChildGuard {
    fn wait_within(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = self.0.kill();
                let _ = self.0.wait();
                panic!("probe child did not exit within {timeout:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn hold_probe(path: &Path, op: &str, ready: &Path) -> ChildGuard {
    ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "session_lease::lease_process_probe",
                "--test-threads=1",
            ])
            .env("CHAT_SESSION_LEASE_PROBE", path)
            .env("CHAT_SESSION_LEASE_OP", op)
            .env("CHAT_SESSION_LEASE_READY", ready)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    )
}

fn wait_ready(ready: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !ready.exists() {
        if std::time::Instant::now() > deadline {
            panic!("probe did not become ready");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Second process, invoked with `--exact lease_process_probe`.
#[test]
fn lease_process_probe() {
    let Ok(path) = std::env::var("CHAT_SESSION_LEASE_PROBE") else {
        return;
    };
    let path = PathBuf::from(path);
    let op = std::env::var("CHAT_SESSION_LEASE_OP").unwrap_or_default();
    let ready = std::env::var("CHAT_SESSION_LEASE_READY")
        .ok()
        .map(PathBuf::from);
    let code = match op.as_str() {
        "acquire" => match SessionWriteLease::acquire(&path) {
            Ok(_lease) => 0,
            Err(_) => 2,
        },
        "acquire_hold" => match SessionWriteLease::acquire(&path) {
            Ok(_lease) => {
                let ready = ready.expect("ready path");
                fs::write(&ready, b"ready").unwrap();
                let release = ready.with_extension("release");
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                while !release.exists() {
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                0
            }
            Err(_) => 2,
        },
        "spawn" | "load" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let result = if op == "spawn" {
                    ChatStateHandle::spawn(path.clone(), "sys".into()).await
                } else {
                    ChatStateHandle::load(path.clone(), "sys".into()).await
                };
                match result {
                    Ok(_chat) => {
                        if let Some(ready) = &ready {
                            fs::write(ready, b"ready").unwrap();
                            let release = ready.with_extension("release");
                            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                            while !release.exists() {
                                if tokio::time::Instant::now() >= deadline {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                        0
                    }
                    Err(_) => 2,
                }
            })
        }
        _ => 3,
    };
    std::process::exit(code);
}

#[test]
fn leases_reject_second_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    fs::write(&path, b"original").unwrap();
    let _held = SessionWriteLease::acquire(&path).unwrap();

    let second_writer = foreign_probe(&path, "acquire");
    assert!(second_writer.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"original");
}

#[test]
fn lock_file_presence_does_not_refuse() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    fs::write(&path, b"session").unwrap();
    let anchor = session_write_lock_path(&path);
    fs::write(&anchor, b"stale-not-a-lock").unwrap();

    let lease = SessionWriteLease::acquire(&path);
    assert!(lease.is_ok());
}

#[tokio::test]
async fn writer_keeps_lease_until_supervisor_confirms_stop() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    let second_writer = SessionWriteLease::acquire(&path);
    assert!(second_writer.is_err());
    chat.shutdown_history().await.unwrap();
    assert!(SessionWriteLease::acquire(&path).is_ok());
    drop(chat);
}

#[tokio::test]
async fn frontends_contend_for_the_same_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("keep".into()).await.unwrap();
    let before = fs::read(&path).unwrap();

    let second_writer = foreign_probe(&path, "load");
    assert!(second_writer.is_err());
    assert_eq!(fs::read(&path).unwrap(), before);

    chat.shutdown_history().await.unwrap();

    drop(chat);
    let reloaded = ChatStateHandle::load(path.clone(), "sys".into())
        .await
        .unwrap();
    let spawned = foreign_probe(&path, "spawn");
    assert!(spawned.is_err());
    reloaded.shutdown_history().await.unwrap();
    drop(reloaded);
}

#[tokio::test]
async fn second_process_blocked_during_recovery_repair() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    fs::write(
        &path,
        "{\"schema_version\":2}\n{\"type\":\"system\",\"content\":\"sys\"}\n",
    )
    .unwrap();
    let journal = path.with_file_name("history.jsonl.rewind_txn.json");
    fs::write(
        &journal,
        serde_json::json!({
            "id": "txn-recover",
            "target": 1,
            "phase": "prepared",
            "write_root": dir.path(),
            "session_path": &path,
            "file_backups": [],
            "staged_files": [],
            "conversation_tmp": dir.path().join("missing-conv"),
            "meta_tmp": dir.path().join("missing-meta"),
            "points_tmp": dir.path().join("missing-points"),
            "conversation_backup": null,
            "meta_backup": null,
            "points_backup": null
        })
        .to_string(),
    )
    .unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::RecoveryRepair);
    let loading = tokio::spawn({
        let path = path.clone();
        async move { ChatStateHandle::load(path, "sys".into()).await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .expect("recovery pause");
    let second_writer = foreign_probe(&path, "load");
    assert!(second_writer.is_err());
    gate.release();
    let chat = loading.await.unwrap().unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    assert!(!journal.exists());
}

#[tokio::test]
async fn second_process_blocked_during_rewind() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "sys".into())
        .await
        .unwrap();
    chat.push_user_message("one".into()).await.unwrap();
    let items = chat.items().await.unwrap();
    let before = fs::read(&path).unwrap();
    let gate = arm_writer_pause_for_test(&path, WriterPause::Rewind);
    let rewinding = tokio::spawn({
        let chat = chat.clone();
        let items = items.clone();
        async move {
            chat.prepare_rewind(items.to_vec(), "txn-lease".into())
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .expect("rewind pause");
    let second_writer = foreign_probe(&path, "spawn");
    assert!(second_writer.is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    gate.release();
    let guard = rewinding.await.unwrap().unwrap();
    guard.abort().await.unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
}

#[tokio::test]
async fn lease_anchor_survives_jsonl_rename_and_rewrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    let chat = ChatStateHandle::spawn(path.clone(), "old-sys".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    drop(chat);
    let anchor = session_write_lock_path(&path);
    let before = fs::metadata(&anchor).unwrap();
    let before_id = (before.dev(), before.ino());

    let parked = dir.path().join("history-parked.jsonl");
    fs::rename(&path, &parked).unwrap();
    let during_rename = SessionWriteLease::acquire(&path);
    assert!(during_rename.is_ok());
    drop(during_rename);
    assert_eq!(
        {
            let meta = fs::metadata(&anchor).unwrap();
            (meta.dev(), meta.ino())
        },
        before_id
    );
    fs::rename(&parked, &path).unwrap();

    let gate = arm_writer_pause_for_test(&path, WriterPause::Rewrite);
    let loading = tokio::spawn({
        let path = path.clone();
        async move { ChatStateHandle::load(path, "new-sys".into()).await }
    });
    tokio::time::timeout(Duration::from_secs(10), gate.wait_entered())
        .await
        .expect("rewrite pause");
    let second_writer = foreign_probe(&path, "acquire");
    assert!(second_writer.is_err());
    let mid = fs::metadata(&anchor).unwrap();
    assert_eq!((mid.dev(), mid.ino()), before_id);
    gate.release();
    let chat = loading.await.unwrap().unwrap();
    let after = fs::metadata(&anchor).unwrap();
    assert_eq!((after.dev(), after.ino()), before_id);
    chat.shutdown_history().await.unwrap();
    drop(chat);
}

#[test]
fn lease_released_after_normal_and_killed_process() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.jsonl");
    fs::write(&path, b"session").unwrap();
    let ready = dir.path().join("ready");
    let mut child = hold_probe(&path, "acquire_hold", &ready);
    wait_ready(&ready);
    let release = ready.with_extension("release");
    let mut release_file = fs::File::create(&release).unwrap();
    writeln!(release_file, "go").unwrap();
    let status = child.wait_within(Duration::from_secs(5));
    assert!(status.success(), "{status:?}");
    let recovered = SessionWriteLease::acquire(&path);
    assert!(recovered.is_ok());
    drop(recovered);

    let ready = dir.path().join("ready-kill");
    let mut child = hold_probe(&path, "acquire_hold", &ready);
    wait_ready(&ready);
    child.0.kill().unwrap();
    let status = child.wait_within(Duration::from_secs(5));
    assert!(!status.success(), "{status:?}");
    assert!(SessionWriteLease::acquire(&path).is_ok());
}
