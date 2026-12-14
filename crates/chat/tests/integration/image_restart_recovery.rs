use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use chat::{
    client_insert_fault::InsertPoint, image_dir_for, remove_session_artifacts, rewind_history_path,
    ChatStateHandle, ClientContentStore, StagedImages,
};
use protocol::{
    ClientMessageMeta, ContentBudget, ConversationItem, FittedImage, ImageRef, ToolResultItem,
    UserItem,
};
use serde_json::{json, Value};

fn pending_path_for(session: &Path) -> PathBuf {
    let mut name = session.file_name().unwrap_or_default().to_os_string();
    name.push(".images.pending");
    session.with_file_name(name)
}

fn image_fixture(tag: &[u8]) -> FittedImage {
    FittedImage {
        bytes: tag.to_vec(),
        mime: "image/png",
        width: 1,
        height: 1,
        decoded_width: 1,
        decoded_height: 1,
    }
}

fn user_item_with_images(content: &str, images: Vec<ImageRef>) -> UserItem {
    UserItem {
        content: content.into(),
        images,
        prompt_index: None,
        skill_invocation: None,
        created_at: None,
        interjection: false,
        client_message: None,
        user_authored_text: None,
    }
}

fn blocks(text: &str) -> Vec<Value> {
    vec![json!({
        "type": "text",
        "text": text,
        "annotations": {"audience": ["user"], "note": "not-a-system-instruction"}
    })]
}

fn spawn_child(test_name: &str, session: &Path, record_path: &Path, mode: &str) -> i32 {
    let status = Command::new(std::env::current_exe().unwrap())
        .arg(format!("image_restart_recovery::{test_name}"))
        .arg("--exact")
        .arg("--ignored")
        .env("ACP_IMG_RECOVERY_SESSION", session)
        .env("ACP_IMG_RECOVERY_RECORD", record_path)
        .env("ACP_IMG_RECOVERY_MODE", mode)
        .status()
        .unwrap();
    status.code().expect("child exited with signal")
}

#[test]
#[ignore = "launched by parent restart recovery tests"]
fn image_recovery_crash_child() {
    let session = PathBuf::from(std::env::var_os("ACP_IMG_RECOVERY_SESSION").unwrap());
    let record_path = PathBuf::from(std::env::var_os("ACP_IMG_RECOVERY_RECORD").unwrap());
    let mode = std::env::var("ACP_IMG_RECOVERY_MODE").unwrap();

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();

    runtime.block_on(async {
        let chat = ChatStateHandle::spawn(session.clone(), "sys".into())
            .await
            .unwrap();
        let store = chat.image_store().unwrap();

        match mode.as_str() {
            "orphan_budgeted" => {
                let budget = ContentBudget::new(1, 4096);
                let mut staged = StagedImages::new(store).with_cleanup_budget(budget);
                let path = staged
                    .store(&image_fixture(b"orphan-budgeted-png"))
                    .unwrap();
                std::fs::write(&record_path, path.to_string_lossy().as_bytes()).unwrap();
                std::mem::forget(staged);
                std::process::exit(81);
            }
            "orphan_unbudgeted" => {
                let mut staged = StagedImages::new(store);
                let path = staged
                    .store(&image_fixture(b"orphan-unbudgeted-png"))
                    .unwrap();
                std::fs::write(&record_path, path.to_string_lossy().as_bytes()).unwrap();
                std::mem::forget(staged);
                std::process::exit(81);
            }
            "committed_disarmed_via_receipt_fault" => {
                let budget = ContentBudget::new(1, 4096);
                let mut staged = StagedImages::new(store).with_cleanup_budget(budget);
                let img_path = staged
                    .store(&image_fixture(b"committed-receipt-fault"))
                    .unwrap();
                let sidecar = ClientContentStore::open(&session).unwrap();
                let prepared = sidecar
                    .publish_ready(sidecar.stage(blocks("with-image")).await.unwrap())
                    .await
                    .unwrap()
                    .with_images(Some(staged));
                let meta = ClientMessageMeta {
                    message_id: "msg-receipt-fault".into(),
                    content_ref: prepared.content_ref().clone(),
                    history_epoch: 0,
                };
                chat::client_insert_fault::arm(&session, InsertPoint::Receipt);
                let err = chat
                    .append_client_user(
                        user_item_with_images(
                            "with-image",
                            vec![ImageRef::path(img_path.to_string_lossy().into_owned())],
                        ),
                        prepared,
                        meta,
                    )
                    .await
                    .unwrap_err();
                assert_eq!(err, chat::PromptInsertError::CommitUnknown);
                std::fs::write(&record_path, img_path.to_string_lossy().as_bytes()).unwrap();
                std::process::exit(81);
            }
            "committed_normal_and_orphan" => {
                let budget = ContentBudget::new(1, 4096);
                let mut committed_staged =
                    StagedImages::new(store.clone()).with_cleanup_budget(budget.clone());
                let committed_path = committed_staged
                    .store(&image_fixture(b"committed-normal"))
                    .unwrap();
                let sidecar = ClientContentStore::open(&session).unwrap();
                let prepared = sidecar
                    .publish_ready(sidecar.stage(blocks("committed")).await.unwrap())
                    .await
                    .unwrap()
                    .with_images(Some(committed_staged));
                let meta = ClientMessageMeta {
                    message_id: "msg-normal".into(),
                    content_ref: prepared.content_ref().clone(),
                    history_epoch: 0,
                };
                chat.append_client_user(
                    user_item_with_images(
                        "committed",
                        vec![ImageRef::path(
                            committed_path.to_string_lossy().into_owned(),
                        )],
                    ),
                    prepared,
                    meta,
                )
                .await
                .unwrap();

                let mut orphan_staged = StagedImages::new(store).with_cleanup_budget(budget);
                let orphan_path = orphan_staged
                    .store(&image_fixture(b"orphan-alongside-committed"))
                    .unwrap();
                std::fs::write(
                    &record_path,
                    format!("{}\n{}", committed_path.display(), orphan_path.display()),
                )
                .unwrap();
                std::mem::forget(orphan_staged);
                std::process::exit(81);
            }
            "two_orphans" => {
                let budget = ContentBudget::new(2, 8192);
                let mut staged = StagedImages::new(store).with_cleanup_budget(budget);
                let first = staged.store(&image_fixture(b"first-bytes")).unwrap();
                let second = staged.store(&image_fixture(b"second-bytes")).unwrap();
                std::fs::write(
                    &record_path,
                    format!("{}\n{}", first.display(), second.display()),
                )
                .unwrap();
                std::mem::forget(staged);
                std::process::exit(81);
            }
            "non_matching_prep" => {
                let budget = ContentBudget::new(4, 16 * 1024);
                let mut staged = StagedImages::new(store).with_cleanup_budget(budget);
                let modified_same_inode =
                    staged.store(&image_fixture(b"original-content-1")).unwrap();
                let replaced_inode = staged.store(&image_fixture(b"original-content-2")).unwrap();
                let replaced_symlink = staged.store(&image_fixture(b"original-content-3")).unwrap();
                let untouched_orphan = staged.store(&image_fixture(b"untouched-orphan-4")).unwrap();
                std::fs::write(
                    &record_path,
                    format!(
                        "{}\n{}\n{}\n{}",
                        modified_same_inode.display(),
                        replaced_inode.display(),
                        replaced_symlink.display(),
                        untouched_orphan.display(),
                    ),
                )
                .unwrap();
                std::mem::forget(staged);
                std::process::exit(81);
            }
            other => panic!("unknown child mode: {other}"),
        }
    });
}

#[tokio::test]
async fn orphan_staged_image_is_recovered_after_process_crash() {
    for mode in ["orphan_budgeted", "orphan_unbudgeted"] {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("staged_path");

        let code = spawn_child("image_recovery_crash_child", &session, &record, mode);
        assert_eq!(code, 81);

        let staged_path = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        assert!(
            staged_path.is_file(),
            "image should exist after crash ({mode})"
        );
        let pending_path = pending_path_for(&session);
        assert!(
            pending_path.is_file(),
            "pending ledger should exist before reload ({mode})"
        );

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(
            !staged_path.exists(),
            "orphan image must be reclaimed on reload ({mode})"
        );
        assert!(
            !pending_path.exists(),
            "pending ledger must be removed after recovery ({mode})"
        );
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn committed_and_rewind_referenced_images_survive_recovery() {
    // 1. Committed normally clears pending immediately; orphan alongside is recovered on reload.
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("paths");

        let code = spawn_child(
            "image_recovery_crash_child",
            &session,
            &record,
            "committed_normal_and_orphan",
        );
        assert_eq!(code, 81);

        let paths: Vec<PathBuf> = std::fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect();
        let committed = &paths[0];
        let orphan = &paths[1];
        assert!(committed.is_file());
        assert!(orphan.is_file());
        let pending_text = std::fs::read_to_string(pending_path_for(&session)).unwrap();
        assert!(
            !pending_text.contains(committed.file_name().unwrap().to_str().unwrap()),
            "confirm_committed must clear committed image from pending: {pending_text}"
        );
        assert!(
            pending_text.contains(orphan.file_name().unwrap().to_str().unwrap()),
            "orphan image must remain in pending: {pending_text}"
        );

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(committed.is_file());
        assert!(!orphan.exists());
        assert!(!pending_path_for(&session).exists());
        chat.shutdown_history().await.unwrap();
    }

    // 2. Receipt fault leaves CommitUnknown (disarm without confirm_committed), transcript has the row:
    //    reload keeps the committed image and cleans .images.pending.
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("path");

        let code = spawn_child(
            "image_recovery_crash_child",
            &session,
            &record,
            "committed_disarmed_via_receipt_fault",
        );
        assert_eq!(code, 81);

        let committed = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        assert!(committed.is_file());
        assert!(pending_path_for(&session).is_file());

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(
            committed.is_file(),
            "committed image must survive recovery even if confirm_committed did not run"
        );
        assert!(!pending_path_for(&session).exists());
        chat.shutdown_history().await.unwrap();
    }

    // 3. Images referenced only in .rewind_history (UserItem & ToolResultItem) must survive recovery.
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("paths");

        let code = spawn_child(
            "image_recovery_crash_child",
            &session,
            &record,
            "two_orphans",
        );
        assert_eq!(code, 81);

        let paths: Vec<PathBuf> = std::fs::read_to_string(&record)
            .unwrap()
            .lines()
            .map(PathBuf::from)
            .collect();
        let rewind_user_img = &paths[0];
        let rewind_tool_img = &paths[1];

        let rewind_user = ConversationItem::User(user_item_with_images(
            "old user turn",
            vec![ImageRef::path(
                rewind_user_img.to_string_lossy().into_owned(),
            )],
        ));
        let rewind_tool = ConversationItem::ToolResult(ToolResultItem {
            tool_call_id: "call_1".into(),
            content: "screenshot".into(),
            images: vec![ImageRef::path(
                rewind_tool_img.to_string_lossy().into_owned(),
            )],
            ok: Some(true),
            display: None,
            outcome: None,
            control: None,
        });
        let rewind_content = format!(
            "{{\"schema_version\":2}}\n{}\n{}\n",
            serde_json::to_string(&rewind_user).unwrap(),
            serde_json::to_string(&rewind_tool).unwrap()
        );
        std::fs::write(rewind_history_path(&session), rewind_content).unwrap();

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(rewind_user_img.is_file());
        assert!(rewind_tool_img.is_file());
        assert!(!pending_path_for(&session).exists());
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn non_matching_modified_replaced_or_symlinked_files_are_never_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let record = dir.path().join("paths");
    assert_eq!(
        spawn_child(
            "image_recovery_crash_child",
            &session,
            &record,
            "non_matching_prep",
        ),
        81
    );
    let paths: Vec<PathBuf> = std::fs::read_to_string(&record)
        .unwrap()
        .lines()
        .map(PathBuf::from)
        .collect();
    let modified_same_inode = &paths[0];
    let replaced_inode = &paths[1];
    let replaced_symlink = &paths[2];
    let untouched_orphan = &paths[3];

    let img_dir = image_dir_for(&session);
    let keep_unregistered = img_dir.join("keep.png");
    std::fs::write(&keep_unregistered, b"external-keep").unwrap();

    // Same inode, modified content (same length so hash check catches it too!)
    let before_ino = std::fs::metadata(modified_same_inode).unwrap().ino();
    std::fs::write(modified_same_inode, b"tampered-content-1").unwrap();
    assert_eq!(
        std::fs::metadata(modified_same_inode).unwrap().ino(),
        before_ino
    );

    // Different inode at same filename (create replacement before unlinking so
    // filesystems that recycle freed inodes must allocate a distinct inode).
    let replaced_before_ino = std::fs::metadata(replaced_inode).unwrap().ino();
    let replacement_tmp = dir.path().join("replacement-inode.tmp");
    std::fs::write(&replacement_tmp, b"original-content-2").unwrap();
    std::fs::rename(&replacement_tmp, replaced_inode).unwrap();
    assert_ne!(
        std::fs::metadata(replaced_inode).unwrap().ino(),
        replaced_before_ino
    );

    // Symlink at same filename pointing outside
    let outside_target = dir.path().join("outside.png");
    std::fs::write(&outside_target, b"outside-secret").unwrap();
    std::fs::remove_file(replaced_symlink).unwrap();
    std::os::unix::fs::symlink(&outside_target, replaced_symlink).unwrap();

    let reloaded = ChatStateHandle::load(session.clone(), "sys".into())
        .await
        .unwrap();

    assert_eq!(std::fs::read(&keep_unregistered).unwrap(), b"external-keep");
    assert_eq!(
        std::fs::read(modified_same_inode).unwrap(),
        b"tampered-content-1"
    );
    assert_eq!(
        std::fs::read(replaced_inode).unwrap(),
        b"original-content-2"
    );
    assert!(std::fs::symlink_metadata(replaced_symlink)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read(&outside_target).unwrap(), b"outside-secret");
    assert!(
        !untouched_orphan.exists(),
        "untouched orphan must be reclaimed"
    );
    assert!(!pending_path_for(&session).exists());

    reloaded.shutdown_history().await.unwrap();
}

#[tokio::test]
async fn corrupted_transcript_or_rewind_history_skips_image_sweep() {
    // 1. Torn tail on main transcript
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("path");
        assert_eq!(
            spawn_child(
                "image_recovery_crash_child",
                &session,
                &record,
                "orphan_budgeted",
            ),
            81
        );
        let orphan = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        let mut bytes = std::fs::read(&session).unwrap();
        bytes.extend_from_slice(br#"{"type":"user","content":"torn"#);
        std::fs::write(&session, bytes).unwrap();

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(orphan.is_file(), "torn tail must suppress image sweep");
        assert!(pending_path_for(&session).is_file());
        chat.shutdown_history().await.unwrap();
    }

    // 2. Skipped terminated malformed line on main transcript
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("path");
        assert_eq!(
            spawn_child(
                "image_recovery_crash_child",
                &session,
                &record,
                "orphan_budgeted",
            ),
            81
        );
        let orphan = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        let mut bytes = std::fs::read(&session).unwrap();
        bytes.extend_from_slice(b"not-json\n");
        std::fs::write(&session, bytes).unwrap();

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(
            orphan.is_file(),
            "skipped malformed line must suppress image sweep"
        );
        assert!(pending_path_for(&session).is_file());
        chat.shutdown_history().await.unwrap();
    }

    // 3. Corrupted .rewind_history (torn tail or malformed line)
    {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("session.jsonl");
        let record = dir.path().join("path");
        assert_eq!(
            spawn_child(
                "image_recovery_crash_child",
                &session,
                &record,
                "orphan_budgeted",
            ),
            81
        );
        let orphan = PathBuf::from(std::fs::read_to_string(&record).unwrap());
        std::fs::write(
            rewind_history_path(&session),
            b"{\"schema_version\":2}\n{\"type\":\"user\",\"content\":\"torn",
        )
        .unwrap();

        let chat = ChatStateHandle::load(session.clone(), "sys".into())
            .await
            .unwrap();
        assert!(
            orphan.is_file(),
            "corrupted rewind history must suppress image sweep"
        );
        assert!(pending_path_for(&session).is_file());
        chat.shutdown_history().await.unwrap();
    }
}

#[tokio::test]
async fn remove_session_artifacts_cleans_pending_images_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("session.jsonl");
    let record = dir.path().join("path");
    assert_eq!(
        spawn_child(
            "image_recovery_crash_child",
            &session,
            &record,
            "orphan_budgeted",
        ),
        81
    );
    let img_path = PathBuf::from(std::fs::read_to_string(&record).unwrap());

    let pending_path = pending_path_for(&session);
    assert!(img_path.is_file());
    assert!(pending_path.is_file());

    remove_session_artifacts(&session).await.unwrap();
    assert!(!img_path.exists());
    assert!(!pending_path.exists());
}
