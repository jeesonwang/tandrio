//! This integration-test binary isolates the allocation witness from other tests.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering};

struct Allocator;
const TOKIO_FILE_CHUNK: usize = 2 * 1024 * 1024;
static LIVE_CHUNKS: AtomicIsize = AtomicIsize::new(0);
static WATCH_HISTORY_LOAD: AtomicBool = AtomicBool::new(false);
static LARGE_LOAD_ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn observe_load_allocation(size: usize) {
    if size >= 1024 * 1024 && WATCH_HISTORY_LOAD.load(Ordering::Relaxed) {
        LARGE_LOAD_ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
    }
}

unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            observe_load_allocation(layout.size());
            if layout.size() == TOKIO_FILE_CHUNK {
                LIVE_CHUNKS.fetch_add(1, Ordering::SeqCst);
            }
        }
        pointer
    }
    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe { System.dealloc(pointer, layout) };
        if layout.size() == TOKIO_FILE_CHUNK {
            LIVE_CHUNKS.fetch_sub(1, Ordering::SeqCst);
        }
    }
    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let output = unsafe { System.realloc(pointer, layout, size) };
        if !output.is_null() {
            observe_load_allocation(size);
            if layout.size() == TOKIO_FILE_CHUNK {
                LIVE_CHUNKS.fetch_sub(1, Ordering::SeqCst);
            }
            if size == TOKIO_FILE_CHUNK {
                LIVE_CHUNKS.fetch_add(1, Ordering::SeqCst);
            }
        }
        output
    }
}
#[global_allocator]
static ALLOCATOR: Allocator = Allocator;

// One test in this binary: no other tests can contaminate the allocator witness.
#[tokio::test]
async fn actual_file_writer_does_not_retain_an_independent_content_chunk() {
    use chat::{arm_writer_pause_for_test, WriterPause};
    use std::io::Read;
    use std::time::Duration;
    assert_sidecar_sweep_does_not_read_a_second_full_history().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("history.jsonl");
    let before = LIVE_CHUNKS.load(Ordering::SeqCst);
    let bootstrap_gate = arm_writer_pause_for_test(&path, WriterPause::HistoryBootstrap);
    let starting = tokio::spawn({
        let path = path.clone();
        async move { chat::ChatStateHandle::spawn(path, "b".repeat(3 * 1024 * 1024 + 31)).await }
    });
    tokio::time::timeout(Duration::from_secs(10), bootstrap_gate.wait_entered())
        .await
        .unwrap();
    let bootstrap_chunks = LIVE_CHUNKS.load(Ordering::SeqCst) - before;
    assert!(std::fs::metadata(&path).unwrap().len() > 3 * 1024 * 1024);
    bootstrap_gate.release();
    let chat = starting.await.unwrap().unwrap();
    let body = "x".repeat(3 * 1024 * 1024 + 17);
    chat.push_user_message(body).await.unwrap();
    let retained = LIVE_CHUNKS.load(Ordering::SeqCst) - before;
    let persisted = std::fs::read(&path).unwrap();
    assert!(persisted.ends_with(b"\n") && persisted.len() > 6 * 1024 * 1024);
    let mut old_reader = std::fs::File::open(&path).unwrap();
    let temp = path.with_file_name("history.jsonl.tmp");
    let temp_gate = arm_writer_pause_for_test(&temp, WriterPause::HistoryTempFlush);
    let rewriting = tokio::spawn({
        let chat = chat.clone();
        async move {
            chat.push_items_batch(vec![protocol::ConversationItem::system_reminder(
                "new temp item",
            )])
            .await
        }
    });
    tokio::time::timeout(Duration::from_secs(10), temp_gate.wait_entered())
        .await
        .unwrap();
    let temp_chunks = LIVE_CHUNKS.load(Ordering::SeqCst) - before;
    assert!(std::fs::metadata(&temp).unwrap().len() > persisted.len() as u64);
    let mut original_inode = Vec::new();
    old_reader.read_to_end(&mut original_inode).unwrap();
    assert_eq!(
        original_inode, persisted,
        "real old fd remains live while the temp is open"
    );
    temp_gate.release();
    rewriting.await.unwrap().unwrap();
    chat.push_user_message("after atomic reopen".into())
        .await
        .unwrap();
    chat.shutdown_history().await.unwrap();
    assert_eq!(
        LIVE_CHUNKS.load(Ordering::SeqCst),
        before,
        "real close/join frees every chunk"
    );
    assert_eq!(
        bootstrap_chunks, 0,
        "bootstrap retained a separate Tokio File chunk"
    );
    assert_eq!(
        retained, 0,
        "flushed real File retained an independent uncharged chunk"
    );
    assert_eq!(
        temp_chunks, 0,
        "old writer and real open temp must not retain Tokio chunks"
    );

    // Preserve the original exact 16 MiB encoded maximum, excluding newline.
    // Worst escaping must use bounded actual writes, including in bootstrap,
    // ordinary append and the atomic temp writer.
    const MAX: usize = 16 * 1024 * 1024;
    let fixed = serde_json::to_vec(&protocol::ConversationItem::system_reminder(""))
        .unwrap()
        .len();
    let count = (MAX - fixed) / 6;
    let tail = (MAX - fixed) % 6;
    let mut escaped = "\0".repeat(count);
    escaped.push_str(&"x".repeat(tail));
    let boundary = protocol::ConversationItem::system_reminder(escaped);
    assert_eq!(serde_json::to_vec(&boundary).unwrap().len(), MAX);
    let path = directory.path().join("maximum.jsonl");
    let budget = protocol::ContentBudget::new(32, 512 * 1024 * 1024);
    let calls_before = chat::persist_fault::history_stream_write_calls_for_test();
    let maximum = chat::ChatStateHandle::spawn_with_environment_budget(
        path.clone(),
        "\0".repeat(count),
        None,
        Some(budget.clone()),
    )
    .await
    .unwrap();
    let bootstrap_calls = chat::persist_fault::history_stream_write_calls_for_test() - calls_before;
    assert!(
        bootstrap_calls < MAX / 4096,
        "bootstrap escaped content caused {bootstrap_calls} OS writes"
    );
    let calls_before = chat::persist_fault::history_stream_write_calls_for_test();
    maximum.push_item(boundary).await.unwrap();
    let ordinary_calls = chat::persist_fault::history_stream_write_calls_for_test() - calls_before;
    assert!(
        ordinary_calls < MAX / 4096,
        "ordinary escaped content caused {ordinary_calls} OS writes"
    );
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(
        bytes
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .next_back()
            .unwrap()
            .len(),
        MAX
    );
    let original_len = bytes.len();
    let oversized = protocol::ConversationItem::system_reminder("x".repeat(MAX - fixed + 1));
    assert!(
        matches!(maximum.push_item(oversized).await, Err(chat::ChatError::OversizedJsonlItem { bytes, max }) if bytes == MAX + 1 && max == MAX)
    );
    assert_eq!(std::fs::metadata(&path).unwrap().len(), original_len as u64);
    let calls_before = chat::persist_fault::history_stream_write_calls_for_test();
    maximum
        .push_items_batch(vec![protocol::ConversationItem::system_reminder("temp")])
        .await
        .unwrap();
    let temp_calls = chat::persist_fault::history_stream_write_calls_for_test() - calls_before;
    assert!(
        temp_calls < 2 * MAX / 4096,
        "atomic temp escaped content caused {temp_calls} OS writes"
    );
    maximum.shutdown_history().await.unwrap();
    drop(maximum);
    assert_eq!((budget.snapshot().items, budget.snapshot().bytes), (0, 0));
    eprintln!("actual std File write_all chunk calls: bootstrap={bootstrap_calls}, ordinary={ordinary_calls}, temp={temp_calls}");
}

async fn assert_sidecar_sweep_does_not_read_a_second_full_history() {
    use std::io::Write;

    let mut allocations = [0; 2];
    for (index, torn) in [false, true].into_iter().enumerate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("sweep.jsonl");
        let chat = chat::ChatStateHandle::spawn(path.clone(), "system".into())
            .await
            .unwrap();
        chat.shutdown_history().await.unwrap();
        let store = chat::ClientContentStore::open(&path).unwrap();
        let stage = store
            .stage(vec![
                serde_json::json!({"type":"text","text":"local fixture"}),
            ])
            .await
            .unwrap();
        let prepared = store.publish_ready(stage).await.unwrap();
        let sidecar = store.resolve(prepared.content_ref()).unwrap();
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        // Many short physical lines keep the parser's per-line buffer small.
        let mut padding = [b' '; 8192];
        for line in padding.chunks_exact_mut(256) {
            line[255] = b'\n';
        }
        for _ in 0..160 {
            file.write_all(&padding).unwrap();
        }
        if torn {
            write!(
                file,
                "{{\"content_ref\":{:?}",
                prepared.content_ref().relative_path
            )
            .unwrap();
        }
        drop(prepared);
        file.sync_all().unwrap();
        let expected_len = file.metadata().unwrap().len();
        assert!(expected_len > 1024 * 1024);
        drop(file);

        let budget = protocol::ContentBudget::new(16, 64 * 1024);
        LARGE_LOAD_ALLOCATIONS.store(0, Ordering::SeqCst);
        WATCH_HISTORY_LOAD.store(true, Ordering::SeqCst);
        let loaded = chat::ChatStateHandle::load_with_environment_budget(
            path.clone(),
            "system".into(),
            None,
            Some(budget.clone()),
        )
        .await;
        WATCH_HISTORY_LOAD.store(false, Ordering::SeqCst);
        allocations[index] = LARGE_LOAD_ALLOCATIONS.load(Ordering::SeqCst);
        let loaded = loaded.unwrap();
        assert_eq!(sidecar.is_file(), torn);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), expected_len);
        loaded.shutdown_history().await.unwrap();
        drop(loaded);
        assert_eq!(budget.snapshot().bytes, 0);
    }
    assert_eq!(
        allocations,
        [0, 0],
        "sidecar verification allocated a full transcript"
    );
}
